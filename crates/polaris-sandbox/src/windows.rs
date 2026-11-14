//! Windows process ownership. Confined tokens/grants are admitted separately;
//! this first path accepts only explicitly selected full-access policies.
use crate::controlled::capture::Capture;
use crate::{ControlledEnd, ControlledOutcome, SandboxError, SandboxMode, SandboxPolicy};
use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_INSUFFICIENT_BUFFER, ERROR_OPERATION_ABORTED, HANDLE,
    HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::IO::CancelSynchronousIo;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::*;

pub mod grants;
pub mod helper;
pub mod profiles;

const TICK: Duration = Duration::from_millis(20);
const TERM_GRACE: Duration = Duration::from_millis(500);
const KILL_GRACE: Duration = Duration::from_secs(2);
const DRAIN_GRACE: Duration = Duration::from_millis(200);
const JOB_LIMITS: u32 =
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION;
const UI_LIMITS: u32 = JOB_OBJECT_UILIMIT_HANDLES
    | JOB_OBJECT_UILIMIT_READCLIPBOARD
    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
    | JOB_OBJECT_UILIMIT_GLOBALATOMS
    | JOB_OBJECT_UILIMIT_DESKTOP
    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
    | JOB_OBJECT_UILIMIT_EXITWINDOWS;
const CREATE_FLAGS: u32 =
    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
const MAX_OWNERS: usize = 32;
static OWNERS: AtomicUsize = AtomicUsize::new(0);
static SPAWN_LOCK: Mutex<()> = Mutex::new(());
static PENDING: Mutex<Vec<PendingCleanup>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}
fn bool_result(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle()
}

/// D8: never weaken UI/job restrictions to accommodate an outer job.
pub fn current_process_in_job() -> io::Result<bool> {
    let mut result = 0;
    // SAFETY: current-process pseudo handle is used only for this query.
    unsafe {
        bool_result(IsProcessInJob(GetCurrentProcess(), null_mut(), &mut result))?;
    }
    Ok(result != 0)
}
pub(crate) fn preflight() -> Result<(), SandboxError> {
    if current_process_in_job()
        .map_err(|e| SandboxError::NotEnforced(format!("outer-job query failed: {e}")))?
    {
        return Err(SandboxError::NotEnforced(
            "Windows execution refused inside an outer job; no child was started".into(),
        ));
    }
    Ok(())
}

struct Reservation;
impl Reservation {
    fn acquire() -> io::Result<Self> {
        OWNERS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_OWNERS).then_some(n + 1)
            })
            .map(|_| Self)
            .map_err(|_| io::Error::other("Windows process cleanup capacity exhausted"))
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        OWNERS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut units: Vec<_> = value.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NUL in process argument",
        ));
    }
    units.push(0);
    Ok(units)
}
fn command_line(program: &Path, args: &[String]) -> io::Result<Vec<u16>> {
    let mut output = Vec::new();
    for (i, argument) in std::iter::once(program.as_os_str())
        .chain(args.iter().map(OsStr::new))
        .enumerate()
    {
        if i != 0 {
            output.push(b' ' as u16);
        }
        let units = wide(argument)?;
        // Quote every argument using the CRT backslash/quote convention.
        output.push(b'"' as u16);
        let mut slashes = 0;
        for &unit in &units[..units.len() - 1] {
            if unit == b'\\' as u16 {
                slashes += 1;
                continue;
            }
            let count = if unit == b'"' as u16 {
                slashes * 2 + 1
            } else {
                slashes
            };
            output.extend(std::iter::repeat_n(b'\\' as u16, count));
            slashes = 0;
            output.push(unit);
        }
        output.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
        output.push(b'"' as u16);
    }
    output.push(0);
    if output.len() > 32767 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows command line exceeds 32767 UTF-16 units",
        ));
    }
    Ok(output)
}

fn pipe(child_reads: bool) -> io::Result<(File, OwnedHandle)> {
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    };
    let (mut read, mut write) = (null_mut(), null_mut());
    // SAFETY: outputs are valid; successful handles are immediately owned.
    unsafe {
        bool_result(CreatePipe(&mut read, &mut write, &attributes, 0))?;
        let read = OwnedHandle::from_raw_handle(read);
        let write = OwnedHandle::from_raw_handle(write);
        let (parent, child) = if child_reads {
            (write, read)
        } else {
            (read, write)
        };
        bool_result(SetHandleInformation(raw(&parent), HANDLE_FLAG_INHERIT, 0))?;
        Ok((File::from(parent), child))
    }
}
fn new_job(name: Option<&str>) -> io::Result<OwnedHandle> {
    let security = name.map(|_| grants::JobSecurity::new()).transpose()?;
    let attributes = security.as_ref().map(grants::JobSecurity::attributes);
    let name = name.map(|name| wide(OsStr::new(name))).transpose()?;
    // SAFETY: unnamed, non-inheritable job; all information buffers live through each call.
    unsafe {
        let handle = CreateJobObjectW(
            attributes.as_ref().map_or(null(), |a| a),
            name.as_ref().map_or(null(), |n| n.as_ptr()),
        );
        let error = windows_sys::Win32::Foundation::GetLastError();
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = OwnedHandle::from_raw_handle(handle);
        if name.is_some() && error == windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS {
            return Err(io::Error::other(
                "Private job name collision; no existing job reused",
            ));
        }
        if let Some(security) = &security {
            security.verify(raw(&job))?;
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_LIMITS;
        bool_result(SetInformationJobObject(
            raw(&job),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
        ))?;
        let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: UI_LIMITS,
        };
        bool_result(SetInformationJobObject(
            raw(&job),
            JobObjectBasicUIRestrictions,
            (&ui as *const JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(),
            size_of_val(&ui) as u32,
        ))?;
        Ok(job)
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct AttributeBlock([u8; 16]);
struct Attributes {
    storage: Vec<AttributeBlock>,
    initialized: bool,
}
impl Attributes {
    fn pointer(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage[0].0.as_mut_ptr().cast()
    }
    fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: sizing call intentionally passes a null list.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes);
        }
        if io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
            || bytes == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut list = Self {
            storage: vec![AttributeBlock([0; 16]); bytes.div_ceil(16)],
            initialized: false,
        };
        // SAFETY: allocation has the requested size and alignment.
        unsafe {
            bool_result(InitializeProcThreadAttributeList(
                list.pointer(),
                count,
                0,
                &mut bytes,
            ))?;
        }
        list.initialized = true;
        Ok(list)
    }
    fn add<T>(&mut self, attribute: u32, values: &[T]) -> Result<(), SandboxError> {
        // SAFETY: caller retains values until this list is deleted, not merely until CreateProcessW.
        unsafe {
            bool_result(UpdateProcThreadAttribute(
                self.pointer(),
                0,
                attribute as usize,
                values.as_ptr().cast(),
                size_of_val(values),
                null_mut(),
                null(),
            ))
        }
        .map_err(|error| {
            SandboxError::NotEnforced(format!(
                "Windows process attribute application failed: {error}"
            ))
        })
    }
}
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: only successfully initialized lists are constructed.
        if self.initialized {
            unsafe {
                DeleteProcThreadAttributeList(self.pointer());
            }
        }
    }
}

#[derive(Default)]
struct Reader {
    capture: Arc<Mutex<Capture>>,
    thread: Option<JoinHandle<io::Result<()>>>,
}
impl Reader {
    fn start(&mut self, mut file: File) -> io::Result<()> {
        let capture = Arc::clone(&self.capture);
        self.thread = Some(
            thread::Builder::new()
                .name("polaris-pipe-read".into())
                .spawn(move || {
                    let mut buffer = [0; 8192];
                    loop {
                        match file.read(&mut buffer) {
                            Ok(0) => {
                                lock(&capture).eof = true;
                                return Ok(());
                            }
                            Ok(n) => lock(&capture).push(&buffer[..n]),
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) if e.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) => {
                                lock(&capture).eof = true;
                                return Ok(());
                            }
                            Err(e) => return Err(e),
                        }
                    }
                })?,
        );
        Ok(())
    }
    fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }
    fn cancel(&self) {
        cancel_io(self.thread.as_ref());
    }
    fn join(&mut self) -> io::Result<()> {
        join_worker(&mut self.thread)
    }
}
#[derive(Default)]
struct Writer {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<io::Result<()>>>,
}
impl Writer {
    fn start(&mut self, mut file: File, payload: Vec<u8>) -> io::Result<()> {
        let stop = Arc::clone(&self.stop);
        self.thread = Some(
            thread::Builder::new()
                .name("polaris-pipe-write".into())
                .spawn(move || {
                    let mut offset = 0;
                    while offset < payload.len() && !stop.load(Ordering::Acquire) {
                        match file.write(&payload[offset..payload.len().min(offset + 8192)]) {
                            Ok(0) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::WriteZero,
                                    "child stdin write returned zero",
                                ));
                            }
                            Ok(n) => offset += n,
                            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
                            Err(e)
                                if e.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32)
                                    && stop.load(Ordering::Acquire) =>
                            {
                                return Ok(());
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    Ok(())
                })?,
        );
        Ok(())
    }
    fn cancel(&self) {
        self.stop.store(true, Ordering::Release);
        // Repeat on each tick: cancellation may race with the first blocking write.
        cancel_io(self.thread.as_ref());
    }
    fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }
    fn join(&mut self) -> io::Result<()> {
        join_worker(&mut self.thread)
    }
}
fn cancel_io(worker: Option<&JoinHandle<io::Result<()>>>) {
    if let Some(worker) = worker {
        // SAFETY: JoinHandle retains the thread handle. This only requests cancellation;
        // completion is observed before join/handle release. NOT_FOUND is a normal race.
        unsafe {
            CancelSynchronousIo(worker.as_raw_handle());
        }
    }
}
fn join_worker(worker: &mut Option<JoinHandle<io::Result<()>>>) -> io::Result<()> {
    if let Some(worker) = worker.take() {
        worker
            .join()
            .map_err(|_| io::Error::other("Windows pipe worker panicked"))??;
    }
    Ok(())
}

struct Owned {
    _reservation: Reservation,
    job: OwnedHandle,
    process: OwnedHandle,
    pid: u32,
    status: Option<ExitStatus>,
    stdout: Reader,
    stderr: Reader,
    stdin: Writer,
    problem: Option<String>,
    _profile: Option<profiles::BoundProfile>,
    _profile_environment: Option<profiles::ProfileEnvironment>,
    _profile_job: Option<profiles::ProfileJobLease>,
    runtime: Option<grants::RuntimeLease>,
    _helper: Option<HelperLaunch>,
}
impl Owned {
    fn problem(&mut self, error: impl std::fmt::Display) {
        if self.problem.is_none() {
            self.problem = Some(error.to_string());
        }
    }
    fn kill(&mut self) {
        self.stdin.cancel();
        // SAFETY: retained job handle, never a PID reconstructed after reuse.
        if let Err(e) = unsafe { bool_result(TerminateJobObject(raw(&self.job), 1)) } {
            self.problem(e);
        }
    }
    fn poll(&mut self) -> io::Result<bool> {
        if self.status.is_none() {
            // SAFETY: retained process handle; wait before reading exit code (259 is a valid exit code).
            match unsafe { WaitForSingleObject(raw(&self.process), 0) } {
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    unsafe {
                        bool_result(GetExitCodeProcess(raw(&self.process), &mut code))?;
                    }
                    self.status = Some(ExitStatus::from_raw(code));
                }
                WAIT_TIMEOUT => {}
                _ => return Err(io::Error::last_os_error()),
            }
        }
        let mut accounting: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { zeroed() };
        // SAFETY: correctly sized writable query buffer and retained job handle.
        unsafe {
            bool_result(QueryInformationJobObject(
                raw(&self.job),
                JobObjectBasicAccountingInformation,
                (&mut accounting as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&accounting) as u32,
                null_mut(),
            ))?;
        }
        Ok(accounting.ActiveProcesses == 0
            && self.status.is_some()
            && self.stdout.finished()
            && self.stderr.finished()
            && self.stdin.finished())
    }
    fn finish_workers(&mut self) {
        for result in [self.stdout.join(), self.stderr.join(), self.stdin.join()] {
            if let Err(e) = result {
                self.problem(e);
            }
        }
    }
    fn outcome(&mut self, end: ControlledEnd) -> ControlledOutcome {
        let mut out = lock(&self.stdout.capture);
        let mut err = lock(&self.stderr.capture);
        let stdout = out.text();
        let stderr = err.text();
        ControlledOutcome {
            end,
            status: self.status,
            stdout,
            stderr,
            stdout_truncated: out.truncated,
            stderr_truncated: err.truncated,
            stdout_eof: out.eof,
            stderr_eof: err.eof,
            problem: self.problem.clone(),
            pending: None,
        }
    }
}

/// Cleanup capability backed by retained job/process handles. Dropping it parks
/// ownership; it never detaches live pipe workers or kills by a recycled PID.
pub struct PendingCleanup {
    owned: Option<Owned>,
}
impl std::fmt::Debug for PendingCleanup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingCleanup")
            .field("child_id", &self.child_id())
            .finish()
    }
}
impl PendingCleanup {
    pub fn child_id(&self) -> Option<u32> {
        self.owned.as_ref().map(|o| o.pid)
    }
    pub fn try_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(owned) = self.owned.as_mut() else {
            return Ok(None);
        };
        if !owned.poll()? {
            return Ok(None);
        }
        owned.finish_workers();
        if let Some(runtime) = &mut owned.runtime {
            runtime.finish_confirmed()?;
        }
        let status = owned.status;
        self.owned.take();
        Ok(status)
    }
    pub fn try_stop_and_reap(&mut self) -> io::Result<Option<ExitStatus>> {
        if let Some(owned) = &mut self.owned {
            owned.kill();
        }
        self.try_reap()
    }
}
impl Drop for PendingCleanup {
    fn drop(&mut self) {
        if let Some(mut owned) = self.owned.take() {
            owned.kill();
            lock(&PENDING).push(Self { owned: Some(owned) });
        }
    }
}
pub fn take_pending_cleanups() -> Vec<PendingCleanup> {
    std::mem::take(&mut *lock(&PENDING))
}
pub fn take_pending_cleanup_for(child_id: u32) -> Option<PendingCleanup> {
    let mut pending = lock(&PENDING);
    pending
        .iter()
        .position(|p| p.child_id() == Some(child_id))
        .map(|i| pending.swap_remove(i))
}

fn before_spawn() -> ControlledOutcome {
    ControlledOutcome {
        end: ControlledEnd::CancelledBeforeSpawn,
        status: None,
        stdout: String::new(),
        stderr: String::new(),
        stdout_truncated: false,
        stderr_truncated: false,
        stdout_eof: true,
        stderr_eof: true,
        problem: None,
        pending: None,
    }
}

pub(crate) fn run_authorized(
    policy: &SandboxPolicy,
    program: &Path,
    args: &[String],
    stdin: Option<&str>,
    cwd: Option<&Path>,
    cancelled: impl FnMut() -> bool,
    authorized: impl FnMut() -> bool,
) -> Result<ControlledOutcome, SandboxError> {
    if policy.mode() != SandboxMode::FullAccess || policy.isolated_boundary().is_some() {
        return Err(SandboxError::UnsupportedPlatform);
    }
    run_native(
        RunSpec {
            program,
            args,
            stdin,
            cwd,
            profile: None,
            permit: None,
            helper: None,
        },
        cancelled,
        authorized,
    )
}

/// Host-owned profile path; root ACE admission is provided by the grant owner.
/// Ordinary confined entry stays disabled until that owner/helper are connected.
pub fn run_profile_controlled(
    permit: &grants::ExecutionPermit,
    program: &Path,
    args: &[String],
    stdin: Option<&str>,
    cwd: Option<&Path>,
    cancelled: impl FnMut() -> bool,
    authorized: impl FnMut() -> bool,
) -> Result<ControlledOutcome, SandboxError> {
    let profile = permit.profile();
    run_native(
        RunSpec {
            program,
            args,
            stdin,
            cwd: Some(cwd.unwrap_or(profile.canonical_root())),
            profile: Some(profile.clone()),
            permit: Some(permit),
            helper: None,
        },
        cancelled,
        authorized,
    )
}
#[cfg(test)]
fn run_profile_fixture(
    profile: &profiles::BoundProfile,
    program: &Path,
    args: &[String],
    stdin: Option<&str>,
    cwd: Option<&Path>,
    cancelled: impl FnMut() -> bool,
    authorized: impl FnMut() -> bool,
) -> Result<ControlledOutcome, SandboxError> {
    run_native(
        RunSpec {
            program,
            args,
            stdin,
            cwd: Some(cwd.unwrap_or(profile.canonical_root())),
            profile: Some(profile.clone()),
            permit: None,
            helper: None,
        },
        cancelled,
        authorized,
    )
}
struct RunSpec<'a> {
    program: &'a Path,
    args: &'a [String],
    stdin: Option<&'a str>,
    cwd: Option<&'a Path>,
    profile: Option<profiles::BoundProfile>,
    permit: Option<&'a grants::ExecutionPermit>,
    helper: Option<HelperLaunch>,
}
pub trait HostHelperGuard: Send + Sync {
    fn verify(&self) -> io::Result<()>;
}
pub struct HelperLaunch {
    pub image: std::sync::Arc<helper::HelperImage>,
    pub root: polaris_auth::protection::WindowsPinnedDirectory,
    pub owner: std::sync::Arc<dyn HostHelperGuard>,
}
pub fn host_preflight() -> Result<(), SandboxError> {
    preflight()
}
pub fn run_helper_controlled(
    launch: HelperLaunch,
    permit: Option<&grants::ExecutionPermit>,
    policy: &SandboxPolicy,
    input: &str,
    cancelled: impl FnMut() -> bool,
    authorized: impl FnMut() -> bool,
) -> Result<ControlledOutcome, SandboxError> {
    if policy.isolated_boundary().is_some() {
        return Err(SandboxError::UnsupportedPlatform);
    }
    match (permit, policy.mode()) {
        (Some(permit), mode)
            if mode != SandboxMode::FullAccess
                && profiles::ProfileMode::from_sandbox(mode)
                    .is_ok_and(|mode| mode == permit.profile().mode()) => {}
        (None, SandboxMode::FullAccess) => {}
        _ => {
            return Err(SandboxError::NotEnforced(
                "Helper execution policy differs".into(),
            ));
        }
    }
    let program = launch.image.path().to_owned();
    let cwd = helper::canonical_directory(&launch.root).map_err(SandboxError::Io)?;
    let args = [if permit.is_some() {
        "--serve".to_owned()
    } else {
        "--serve-full-access".to_owned()
    }];
    run_native(
        RunSpec {
            program: &program,
            args: &args,
            stdin: Some(input),
            cwd: Some(&cwd),
            profile: permit.map(|p| p.profile().clone()),
            permit,
            helper: Some(launch),
        },
        cancelled,
        authorized,
    )
}
fn run_native(
    spec: RunSpec<'_>,
    mut cancelled: impl FnMut() -> bool,
    mut authorized: impl FnMut() -> bool,
) -> Result<ControlledOutcome, SandboxError> {
    let RunSpec {
        program,
        args,
        stdin,
        cwd,
        profile,
        permit,
        helper,
    } = spec;
    preflight()?;
    if let Some(helper) = &helper {
        helper.owner.verify()?;
        helper.image.verify()?;
        helper
            .root
            .revalidate()
            .map_err(|_| SandboxError::NotEnforced("Helper root changed".into()))?;
    }
    if crate::broker::from_environment()?.is_some() {
        return Err(SandboxError::NotEnforced(
            "Windows controlled execution does not support broker v1".into(),
        ));
    }
    if !program.is_absolute() || cwd.is_some_and(|cwd| !cwd.is_absolute()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows program and cwd must be absolute",
        )
        .into());
    }
    let application = wide(program.as_os_str())?;
    let mut command = command_line(program, args)?;
    let directory = cwd.map(|path| wide(path.as_os_str())).transpose()?;
    let profile_environment = profile
        .as_ref()
        .map(|profile| profile.environment())
        .transpose()
        .map_err(|e| {
            SandboxError::NotEnforced(format!("AppContainer environment unavailable: {e}"))
        })?;
    let environment = match &profile_environment {
        Some(env) => {
            crate::child_environment::windows_profile_block(&env.temp, &env.local, &env.roaming)?
        }
        None => crate::child_environment::windows_block()?,
    };
    let reservation = Reservation::acquire()?;
    let profile_job = profile
        .as_ref()
        .map(profiles::BoundProfile::begin_job)
        .transpose()
        .map_err(|e| {
            SandboxError::NotEnforced(format!("AppContainer job admission failed: {e}"))
        })?;
    let mut runtime = permit
        .map(grants::ExecutionPermit::begin)
        .transpose()
        .map_err(|e| SandboxError::NotEnforced(format!("Durable grant admission failed: {e}")))?;
    let job = new_job(runtime.as_ref().map(|lease| lease.job.as_str()))
        .map_err(|e| SandboxError::NotEnforced(format!("Windows job setup failed: {e}")))?;
    if let Some(runtime) = &mut runtime {
        runtime
            .arm()
            .map_err(|e| SandboxError::NotEnforced(format!("Cannot persist armed job: {e}")))?;
    }
    let spawn_lock = lock(&SPAWN_LOCK);
    let (input, child_input) = pipe(true)?;
    let (output, child_output) = pipe(false)?;
    let (error, child_error) = pipe(false)?;
    // Buffers precede the list so their storage remains alive through Delete.
    let handles = [raw(&child_input), raw(&child_output), raw(&child_error)];
    let jobs = [raw(&job)];
    let capabilities = profile
        .as_ref()
        .map(|profile| profile.security_capabilities().map(|caps| [caps]))
        .transpose()
        .map_err(|e| SandboxError::NotEnforced(format!("AppContainer binding unavailable: {e}")))?;
    let mut attributes = Attributes::new(if capabilities.is_some() { 3 } else { 2 })
        .map_err(|e| SandboxError::NotEnforced(format!("Windows attribute setup failed: {e}")))?;
    attributes.add(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
    attributes.add(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
    if let Some(capabilities) = &capabilities {
        attributes.add(PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES, capabilities)?;
    }
    if cancelled() {
        return Ok(before_spawn());
    }
    if !authorized() {
        return Err(SandboxError::NotEnforced(
            "execution authorization expired before Windows spawn".into(),
        ));
    }
    if let Some(helper) = &helper {
        helper.owner.verify()?;
        helper.image.verify()?;
        helper
            .root
            .revalidate()
            .map_err(|_| SandboxError::NotEnforced("Helper root changed before spawn".into()))?;
    }
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = handles[0];
    startup.StartupInfo.hStdOutput = handles[1];
    startup.StartupInfo.hStdError = handles[2];
    startup.lpAttributeList = attributes.pointer();
    let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
    // SAFETY: all strings/buffers/attributes are live, only explicit stdio handles inherit;
    // JOB_LIST attaches atomically. Never spawn suspended then assign or retry unconfined.
    if let Some(runtime) = &mut runtime {
        runtime.launching();
    }
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            CREATE_FLAGS,
            environment.as_ptr().cast::<c_void>(),
            directory.as_ref().map_or(null(), |d| d.as_ptr()),
            &startup.StartupInfo,
            &mut info,
        )
    };
    if created == 0 {
        if let Some(runtime) = &mut runtime {
            runtime.no_spawn();
        }
        let error = io::Error::last_os_error();
        return Err(if profile.is_some() {
            SandboxError::NotEnforced(format!("AppContainer startup failed: {error}"))
        } else {
            SandboxError::Io(error)
        });
    }
    // Install the unwind guard before starting workers or calling user callbacks.
    let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
    let primary = unsafe { OwnedHandle::from_raw_handle(info.hThread) };
    let mut pending = PendingCleanup {
        owned: Some(Owned {
            _reservation: reservation,
            job,
            process,
            pid: info.dwProcessId,
            status: None,
            stdout: Reader::default(),
            stderr: Reader::default(),
            stdin: Writer::default(),
            problem: None,
            _profile: profile,
            _profile_environment: profile_environment,
            _profile_job: profile_job,
            runtime,
            _helper: helper,
        }),
    };
    // Test PE only: keep stdin EOF pending for deterministic cancellation and
    // host-abort probes. The ordinary child/job/worker path stays unchanged.
    #[cfg(test)]
    let _fixture_stdin_hold = if pending
        .owned
        .as_ref()
        .is_some_and(|owner| owner._helper.is_some())
    {
        helper::live_tests::retain_stdin(&input, info.dwProcessId)?
    } else {
        None
    };
    drop(primary);
    drop(attributes);
    drop(child_input);
    drop(child_output);
    drop(child_error);
    drop(spawn_lock);
    let owned = pending.owned.as_mut().expect("new owner");
    let setup = (|| -> io::Result<()> {
        owned.stdout.start(output)?;
        owned.stderr.start(error)?;
        match stdin {
            Some(payload) => owned.stdin.start(input, payload.as_bytes().to_vec())?,
            None => drop(input),
        }
        Ok(())
    })();
    let mut stop_at = None;
    let mut was_cancelled = false;
    if let Err(e) = setup {
        owned.problem(e);
        stop_at = Some(Instant::now());
    }
    let mut killed_at = None;
    loop {
        let complete = match owned.poll() {
            Ok(complete) => complete,
            Err(e) => {
                owned.problem(e);
                stop_at.get_or_insert(Instant::now());
                false
            }
        };
        if complete {
            owned.finish_workers();
            if let Some(runtime) = &mut owned.runtime
                && let Err(error) = runtime.finish_confirmed()
            {
                owned.problem(error);
                let mut outcome = owned.outcome(ControlledEnd::StopUnconfirmed);
                outcome.pending = Some(pending);
                return Ok(outcome);
            }
            let outcome = owned.outcome(if was_cancelled {
                ControlledEnd::Cancelled
            } else {
                ControlledEnd::Exited
            });
            pending.owned.take();
            return Ok(outcome);
        }
        let now = Instant::now();
        if !was_cancelled && cancelled() {
            was_cancelled = true;
            let deadline = now + TERM_GRACE;
            stop_at = Some(stop_at.map_or(deadline, |prior| prior.min(deadline)));
        }
        if owned.status.is_some() {
            let deadline = now + DRAIN_GRACE;
            stop_at = Some(stop_at.map_or(deadline, |prior| prior.min(deadline)));
        }
        if stop_at.is_some() {
            owned.stdin.cancel();
        }
        if killed_at.is_none() && stop_at.is_some_and(|deadline| now >= deadline) {
            owned.kill();
            killed_at = Some(now);
        }
        if killed_at.is_some_and(|start| now.duration_since(start) >= KILL_GRACE) {
            owned.stdout.cancel();
            owned.stderr.cancel();
            let mut outcome = owned.outcome(ControlledEnd::StopUnconfirmed);
            outcome.pending = Some(pending);
            return Ok(outcome);
        }
        thread::sleep(TICK);
    }
}

#[cfg(test)]
mod tests;
