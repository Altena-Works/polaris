//! Private durable ownership of named, non-inheritable kill-on-close jobs.
use super::*;
use std::{
    fs::File,
    mem::{size_of, zeroed},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null_mut,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, LocalFree, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::*;

// winnt.h access rights; windows-sys exposes the individual bits behind the
// unrelated SystemServices feature, which this crate does not enable.
const JOB_QUERY_TERMINATE_READ_CONTROL: u32 = 0x0002_000c;
const JOB_ALL_ACCESS: u32 = 0x001f_003f;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LeaseRecord {
    pub id: String,
    pub job: String,
    pub owner_pid: u32,
    pub owner_birth: u64,
    pub owner_image: WindowsFileIdentity,
    pub profile: ProfileBinding,
    pub grants: Vec<String>,
    pub armed: bool,
    pub closed: bool,
}
fn time(value: FILETIME) -> u64 {
    (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime)
}
fn birth(handle: HANDLE) -> io::Result<u64> {
    let (mut created, mut exited, mut kernel, mut user) =
        unsafe { (zeroed(), zeroed(), zeroed(), zeroed()) };
    if unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(time(created))
}
fn current_owner() -> io::Result<(u32, u64, WindowsFileIdentity)> {
    let path = std::env::current_exe()?;
    let file = File::open(path)?;
    Ok((
        unsafe { GetCurrentProcessId() },
        birth(unsafe { GetCurrentProcess() })?,
        WindowsFileIdentity::from_file(&file).map_err(protection)?,
    ))
}
pub(super) fn validate_leases(
    leases: &BTreeMap<String, LeaseRecord>,
    grants: &BTreeMap<String, Entry>,
) -> io::Result<()> {
    if leases.len() > 4096 {
        return Err(invalid("Runtime reference budget exceeded"));
    }
    for (id, row) in leases {
        if !valid_id(id)
            || *id != row.id
            || row.job != format!("Local\\polaris.job.{id}")
            || row.owner_pid == 0
            || row.owner_birth == 0
            || !row.owner_image.is_valid()
            || row.grants.is_empty()
            || row.grants.len() > 64
        {
            return Err(invalid("Invalid durable job ownership record"));
        }
        let mut seen = std::collections::BTreeSet::new();
        for id in &row.grants {
            let entry = grants
                .get(id)
                .ok_or_else(|| invalid("Runtime reference points to missing grant"))?;
            if !seen.insert(id)
                || entry.profile != row.profile
                || (!row.closed && entry.state != GrantState::Applied)
            {
                return Err(invalid("Runtime grant binding differs"));
            }
        }
    }
    Ok(())
}
fn owner_alive(row: &LeaseRecord) -> io::Result<bool> {
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            row.owner_pid,
        )
    };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    if birth(handle.as_raw_handle())? != row.owner_birth {
        return Ok(false);
    }
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) } {
        WAIT_OBJECT_0 => Ok(false),
        WAIT_TIMEOUT => Ok(true),
        _ => Err(io::Error::last_os_error()),
    }
}
pub(super) fn recover(row: &LeaseRecord) -> io::Result<()> {
    // Possessing the journal's exclusive lock proves no live launcher can arm
    // this row. The durable arm always precedes CreateProcessW.
    if !row.armed {
        return Ok(());
    }
    if owner_alive(row)? {
        return Err(invalid(
            "Runtime owner is still alive; grant cannot be revoked",
        ));
    }
    let name = super::super::wide(std::ffi::OsStr::new(&row.job))?;
    let handle = unsafe { OpenJobObjectW(JOB_QUERY_TERMINATE_READ_CONTROL, 0, name.as_ptr()) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        // This private name was never shared with a child. With KILL_ON_JOB_CLOSE,
        // Windows terminates associated processes before destroying the job.
        return if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            Ok(())
        } else {
            Err(error)
        };
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    JobSecurity::new()?.verify(handle.as_raw_handle())?;
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
    if unsafe {
        QueryInformationJobObject(
            handle.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&mut limits as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of_val(&limits) as u32,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if limits.BasicLimitInformation.LimitFlags != super::super::JOB_LIMITS {
        return Err(invalid("Recovered job containment flags differ"));
    }
    let mut ui: JOBOBJECT_BASIC_UI_RESTRICTIONS = unsafe { zeroed() };
    if unsafe {
        QueryInformationJobObject(
            handle.as_raw_handle(),
            JobObjectBasicUIRestrictions,
            (&mut ui as *mut JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(),
            size_of_val(&ui) as u32,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if ui.UIRestrictionsClass != super::super::UI_LIMITS {
        return Err(invalid("Recovered job UI limits differ"));
    }
    if unsafe { TerminateJobObject(handle.as_raw_handle(), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = Instant::now() + Duration::from_secs(2);
    loop {
        let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { zeroed() };
        if unsafe {
            QueryInformationJobObject(
                handle.as_raw_handle(),
                JobObjectBasicAccountingInformation,
                (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                size_of_val(&info) as u32,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if info.ActiveProcesses == 0 {
            return Ok(());
        }
        if Instant::now() >= end {
            return Err(invalid("Recovered job termination unconfirmed"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct RuntimeOwner {
    journal: Mutex<GrantJournal>,
    profile: BoundProfile,
    ids: Vec<String>,
}
/// Constructed only after every required grant is Applied and read back natively.
#[derive(Clone)]
pub struct ExecutionPermit(Arc<RuntimeOwner>);
pub(super) fn permit(
    journal: GrantJournal,
    profile: &BoundProfile,
    ids: &[String],
) -> io::Result<ExecutionPermit> {
    check_ready(&journal, profile, ids)?;
    Ok(ExecutionPermit(Arc::new(RuntimeOwner {
        journal: Mutex::new(journal),
        profile: profile.clone(),
        ids: ids.to_owned(),
    })))
}
fn check_ready(journal: &GrantJournal, profile: &BoundProfile, ids: &[String]) -> io::Result<()> {
    journal.verify()?;
    if profile.state_identity() != journal.storage.identity() {
        return Err(invalid("Execution profile and grant state differ"));
    }
    let binding = profile.binding()?;
    if ids.is_empty() || ids.len() > 64 {
        return Err(invalid("No bounded grant set for execution"));
    }
    let mut project = false;
    let mut seen = std::collections::BTreeSet::new();
    for id in ids {
        let entry = journal
            .journal
            .grants
            .get(id)
            .ok_or_else(|| invalid("Missing execution grant"))?;
        if !seen.insert(id)
            || entry.state != GrantState::Applied
            || entry.profile != binding
            || journal.journal.pending(&entry.root)
        {
            return Err(invalid("Execution grant is stale or unresolved"));
        }
        let handle = journal.bound_handle(entry, profile)?;
        if acl::read(&handle)? != journal.journal.expected(&entry.root, None)? {
            return Err(invalid("Execution root DACL drift"));
        }
        if handle.identity() == binding.root_identity {
            let wanted = if profile.mode() == ProfileMode::ReadOnly {
                Right::ReadExecute
            } else {
                Right::Modify
            };
            project |= entry.right == wanted;
        }
    }
    if !project {
        return Err(invalid(
            "Execution permit lacks the bound project-root grant",
        ));
    }
    Ok(())
}
impl ExecutionPermit {
    pub fn require_readable_root(&self, pin: &WindowsPinnedDirectory) -> io::Result<()> {
        let owner = super::super::lock(&self.0.journal);
        check_ready(&owner, &self.0.profile, &self.0.ids)?;
        pin.revalidate().map_err(protection)?;
        let root = key(pin.identity())?;
        if !self.0.ids.iter().any(|id| {
            owner.journal.grants.get(id).is_some_and(|entry| {
                entry.root == root
                    && entry.right == Right::ReadExecute
                    && entry.state == GrantState::Applied
            })
        }) {
            return Err(invalid("Helper RX grant is absent from execution permit"));
        }
        Ok(())
    }
    pub fn profile(&self) -> &BoundProfile {
        &self.0.profile
    }
    pub(in crate::windows) fn begin(&self) -> io::Result<RuntimeLease> {
        super::super::preflight().map_err(|e| invalid(&e.to_string()))?;
        let mut owner = super::super::lock(&self.0.journal);
        check_ready(&owner, &self.0.profile, &self.0.ids)?;
        owner.journal.leases.retain(|_, entry| !entry.closed);
        if owner.journal.leases.len() >= 4096 {
            return Err(invalid("Runtime ownership journal is full"));
        }
        let (id, pidbirth) = (operation_id()?, current_owner()?);
        let job = format!("Local\\polaris.job.{id}");
        let row = LeaseRecord {
            id: id.clone(),
            job: job.clone(),
            owner_pid: pidbirth.0,
            owner_birth: pidbirth.1,
            owner_image: pidbirth.2,
            profile: self.0.profile.binding()?,
            grants: self.0.ids.clone(),
            armed: false,
            closed: false,
        };
        owner.journal.leases.insert(id.clone(), row);
        owner.save()?;
        Ok(RuntimeLease {
            owner: self.0.clone(),
            id,
            job,
            launched: false,
            finished: false,
        })
    }
}
pub(in crate::windows) struct RuntimeLease {
    owner: Arc<RuntimeOwner>,
    id: String,
    pub job: String,
    launched: bool,
    finished: bool,
}
impl RuntimeLease {
    pub fn arm(&mut self) -> io::Result<()> {
        let mut journal = super::super::lock(&self.owner.journal);
        journal
            .journal
            .leases
            .get_mut(&self.id)
            .ok_or_else(|| invalid("Runtime reference disappeared"))?
            .armed = true;
        journal.save()
    }
    pub fn launching(&mut self) {
        self.launched = true;
    }
    pub fn no_spawn(&mut self) {
        self.launched = false;
    }
    pub fn finish_confirmed(&mut self) -> io::Result<()> {
        if self.finished {
            return Ok(());
        }
        let mut journal = super::super::lock(&self.owner.journal);
        journal
            .journal
            .leases
            .get_mut(&self.id)
            .ok_or_else(|| invalid("Runtime reference disappeared"))?
            .closed = true;
        journal.save()?;
        self.finished = true;
        Ok(())
    }
}
impl Drop for RuntimeLease {
    fn drop(&mut self) {
        if !self.launched && !self.finished {
            let _ = self.finish_confirmed();
        }
    }
}

pub(in crate::windows) struct JobSecurity {
    descriptor: *mut std::ffi::c_void,
    user: String,
}
impl JobSecurity {
    pub fn new() -> io::Result<Self> {
        let mut token = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut buffer = vec![0u64; 1024];
        let mut size = 0;
        if unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                (buffer.len() * 8) as u32,
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if size < size_of::<TOKEN_USER>() as u32 || size as usize > buffer.len() * 8 {
            return Err(invalid("Job owner SID exceeds bound"));
        }
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let start = buffer.as_ptr() as usize;
        let address = sid as usize;
        if address < start
            || address
                .checked_add(8)
                .is_none_or(|end| end > start + size as usize)
            || unsafe { IsValidSid(sid) } == 0
            || address
                .checked_add(unsafe { GetLengthSid(sid) } as usize)
                .is_none_or(|end| end > start + size as usize)
        {
            return Err(invalid("Job owner SID lies outside token buffer"));
        }
        let mut text = null_mut();
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut length = 0;
        while length < 256 && unsafe { *text.add(length) } != 0 {
            length += 1;
        }
        let user = if length == 256 {
            Err(invalid("Job owner SID string exceeds bound"))
        } else {
            String::from_utf16(unsafe { std::slice::from_raw_parts(text, length) })
                .map_err(|_| invalid("Invalid job owner SID"))
        };
        unsafe {
            LocalFree(text.cast());
        }
        let user = user?;
        let sddl = format!("O:{user}D:P(A;;0x1f003f;;;{user})(A;;0x1f003f;;;SY)(A;;0x1f003f;;;BA)");
        let wide = super::super::wide(std::ffi::OsStr::new(&sddl))?;
        let mut descriptor = null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { descriptor, user })
    }
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor,
            bInheritHandle: 0,
        }
    }
    pub fn verify(&self, job: HANDLE) -> io::Result<()> {
        let (mut owner, mut dacl, mut descriptor) = (null_mut(), null_mut(), null_mut());
        let result = unsafe {
            GetSecurityInfo(
                job,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut descriptor,
            )
        };
        if result != 0 {
            if !descriptor.is_null() {
                unsafe {
                    LocalFree(descriptor);
                }
            }
            return Err(io::Error::from_raw_os_error(result as i32));
        }
        let checked = (|| -> io::Result<()> {
            let mut control = 0;
            let mut revision = 0;
            if descriptor.is_null()
                || owner.is_null()
                || unsafe { IsValidSecurityDescriptor(descriptor) } == 0
                || unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) }
                    == 0
                || control & SE_DACL_PROTECTED == 0
                || dacl.is_null()
                || unsafe { IsValidAcl(dacl) } == 0
            {
                return Err(invalid("Job is not privately protected"));
            }
            let sid_string = |sid: PSID| -> io::Result<String> {
                let len = unsafe { GetLengthSid(sid) } as usize;
                if !(8..=68).contains(&len) {
                    return Err(invalid("Invalid job SID"));
                }
                acl::sid_text(unsafe { std::slice::from_raw_parts(sid.cast(), len) })
            };
            if sid_string(owner)? != self.user || unsafe { (*dacl).AceCount } != 3 {
                return Err(invalid("Recovered job owner or ACL differs"));
            }
            let mut expected = std::collections::BTreeSet::from([
                self.user.clone(),
                "S-1-5-18".into(),
                "S-1-5-32-544".into(),
            ]);
            for i in 0..3 {
                let mut ace = null_mut();
                if unsafe { GetAce(dacl, i, &mut ace) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        ace.cast::<u8>(),
                        usize::from((*ace.cast::<ACE_HEADER>()).AceSize),
                    )
                };
                if bytes.len() < 16
                    || bytes[0] != 0
                    || bytes[1] != 0
                    || u32::from_le_bytes(bytes[4..8].try_into().expect("mask")) != JOB_ALL_ACCESS
                    || !expected.remove(&acl::sid_text(&bytes[8..])?)
                {
                    return Err(invalid("Recovered job DACL differs"));
                }
            }
            if !expected.is_empty() {
                return Err(invalid("Recovered job DACL is incomplete"));
            }
            Ok(())
        })();
        unsafe {
            LocalFree(descriptor);
        }
        checked
    }
}
impl Drop for JobSecurity {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.descriptor);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn windows_runtime_unit_owner_birth_and_unarmed_recovery() {
        let (pid, created, image) = current_owner().unwrap();
        let value = serde_json::json!({"id":"a".repeat(32),"job":format!("Local\\polaris.job.{}","a".repeat(32)),"owner_pid":pid,"owner_birth":created,"owner_image":image,
            "profile":{"name":format!("polaris.w.{}","a".repeat(52)),"mode":"workspace-write","root_digest":vec![0u8;32],"root_identity":image,"sid":"S-1-15-2-1234","folder_identity":image},"grants":["b".repeat(32)],"armed":true,"closed":false});
        let mut row: LeaseRecord = serde_json::from_value(value).unwrap();
        assert!(owner_alive(&row).unwrap());
        assert!(recover(&row).is_err());
        row.owner_birth = created.wrapping_add(1);
        assert!(!owner_alive(&row).unwrap());
        row.owner_birth = created;
        row.armed = false;
        recover(&row).unwrap();
    }
}
