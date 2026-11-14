//! Profile ownership is established by a private ledger and native identities,
//! never by deriving a SID from a name alone. No ACE is granted by this module.
use super::{preflight, wide};
use crate::{SandboxError, SandboxMode};
use polaris_auth::{
    AuthError,
    protection::{
        WindowsFamilyDirectory, WindowsFamilyFile, WindowsFileIdentity, WindowsPinnedDirectory,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::Isolation::{
    CreateAppContainerProfile, DeriveAppContainerSidFromAppContainerName, GetAppContainerFolderPath,
};
use windows_sys::Win32::Security::{FreeSid, GetLengthSid, IsValidSid, PSID};
use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
use windows_sys::Win32::System::Com::CoTaskMemFree;

const LEDGER: &str = "windows-profiles.json";
const LOCK: &str = "windows-profiles.lock";
const MAX_BYTES: u64 = 1024 * 1024;
const MAX_PROFILES: usize = 4096;
static TEMPORARY: AtomicU64 = AtomicU64::new(0);
pub(super) type Version = (WindowsFileIdentity, u64, i64, i64);

fn invalid(message: &str) -> io::Error {
    io::Error::other(message.to_owned())
}
fn protection(error: AuthError) -> io::Error {
    match error {
        AuthError::Io(error) => error,
        _ => invalid("Windows profile ledger protection changed"),
    }
}
fn enforced(error: io::Error) -> SandboxError {
    SandboxError::NotEnforced(error.to_string())
}
fn hresult(result: i32) -> io::Result<()> {
    if result < 0 {
        let value = result as u32;
        // Preserve Win32 error classification, notably folder absence after
        // successful deletion. Other HRESULT facilities remain unknown errors.
        if value & 0xffff_0000 == 0x8007_0000 && value & 0xffff != 0 {
            return Err(io::Error::from_raw_os_error((value & 0xffff) as i32));
        }
        Err(invalid(&format!(
            "AppContainer API failed (HRESULT 0x{:08x})",
            result as u32
        )))
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileMode {
    ReadOnly,
    WorkspaceWrite,
}
impl ProfileMode {
    pub fn from_sandbox(mode: SandboxMode) -> io::Result<Self> {
        match mode {
            SandboxMode::ReadOnly => Ok(Self::ReadOnly),
            SandboxMode::WorkspaceWrite => Ok(Self::WorkspaceWrite),
            SandboxMode::FullAccess => {
                Err(invalid("full-access cannot use an AppContainer profile"))
            }
        }
    }
    fn letter(self) -> char {
        match self {
            Self::ReadOnly => 'r',
            Self::WorkspaceWrite => 'w',
        }
    }
}
#[derive(Clone, Copy)]
enum Namespace {
    Product,
    #[cfg(test)]
    Fixture,
}
impl Namespace {
    fn prefix(self) -> &'static str {
        match self {
            Self::Product => "polaris",
            #[cfg(test)]
            Self::Fixture => "p.test",
        }
    }
}
fn base32(bytes: &[u8; 32]) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut output = String::with_capacity(52);
    let mut bits = 0;
    let mut buffer = 0u32;
    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            output.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits != 0 {
        output.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    output
}
fn profile_name(namespace: Namespace, mode: ProfileMode, digest: &[u8; 32]) -> String {
    format!(
        "{}.{}.{}",
        namespace.prefix(),
        mode.letter(),
        base32(digest)
    )
}

struct Root {
    pin: WindowsPinnedDirectory,
    canonical: String,
    digest: [u8; 32],
}
impl Root {
    fn open(path: &Path) -> io::Result<Self> {
        // Pin original components first, before canonicalization can hide aliases.
        let pin = WindowsPinnedDirectory::open_existing(path).map_err(protection)?;
        let canonical = canonical(&pin)?;
        pin.revalidate().map_err(protection)?;
        let digest = Sha256::digest(canonical.as_bytes()).into();
        Ok(Self {
            pin,
            canonical,
            digest,
        })
    }
}
pub(super) fn canonical(pin: &WindowsPinnedDirectory) -> io::Result<String> {
    pin.revalidate().map_err(protection)?;
    let mut buffer = vec![0; 32768];
    // SAFETY: retained no-follow directory handle and bounded writable buffer.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            pin.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            0,
        )
    };
    if length == 0 {
        return Err(io::Error::last_os_error());
    }
    if length as usize >= buffer.len() {
        return Err(invalid("Canonical root exceeds Windows path bound"));
    }
    buffer.truncate(length as usize);
    let text = String::from_utf16(&buffer).map_err(|_| invalid("Canonical root is not Unicode"))?;
    let path = text
        .strip_prefix("\\\\?\\")
        .ok_or_else(|| invalid("Expected verbatim DOS canonical root"))?;
    polaris_auth::protection::validate_windows_absolute_path(Path::new(path))
        .map_err(|_| invalid("Invalid canonical root"))?;
    // The handle resolves component spelling. Normalize the DOS drive letter,
    // retaining the verbatim prefix and the stored spelling of Unicode names.
    let mut bytes = text.into_bytes();
    bytes[4] = bytes[4].to_ascii_uppercase();
    pin.revalidate().map_err(protection)?;
    String::from_utf8(bytes).map_err(|_| invalid("Invalid canonical root encoding"))
}

struct Sid {
    words: Vec<u32>,
}
impl Sid {
    fn pointer(&self) -> PSID {
        self.words.as_ptr().cast_mut().cast()
    }
    fn copy(pointer: PSID) -> io::Result<Self> {
        if pointer.is_null() || unsafe { IsValidSid(pointer) } == 0 {
            return Err(invalid("Invalid AppContainer SID"));
        }
        let length = unsafe { GetLengthSid(pointer) } as usize;
        if !(8..=68).contains(&length) {
            return Err(invalid("AppContainer SID exceeds bound"));
        }
        let mut words = vec![0; length.div_ceil(4)];
        // SAFETY: source is an OS-owned validated SID of length bytes; destination is aligned and sufficient.
        unsafe {
            std::ptr::copy_nonoverlapping(
                pointer.cast::<u8>(),
                words.as_mut_ptr().cast::<u8>(),
                length,
            );
        }
        Ok(Self { words })
    }
    fn derive(name: &str) -> io::Result<Self> {
        let name = wide(OsStr::new(name))?;
        let mut pointer = null_mut();
        let result =
            unsafe { DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut pointer) };
        let allocation = SidAllocation(pointer);
        hresult(result)?;
        Self::copy(allocation.0)
    }
    fn text(&self) -> io::Result<String> {
        let mut pointer = null_mut();
        let result = unsafe { ConvertSidToStringSidW(self.pointer(), &mut pointer) };
        let allocation = LocalAllocation(pointer.cast());
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        let text = read_wide(pointer)?;
        drop(allocation);
        Ok(text)
    }
}
struct SidAllocation(PSID);
impl Drop for SidAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                FreeSid(self.0);
            }
        }
    }
}
struct LocalAllocation(*mut std::ffi::c_void);
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}
struct ComAllocation(*mut u16);
impl Drop for ComAllocation {
    fn drop(&mut self) {
        unsafe {
            CoTaskMemFree(self.0.cast());
        }
    }
}
fn read_wide(pointer: *const u16) -> io::Result<String> {
    if pointer.is_null() {
        return Err(invalid("AppContainer API returned null string"));
    }
    // SAFETY: caller supplies an OS-allocated NUL-terminated string; bound conversion.
    let length = (0..32768)
        .find(|&i| unsafe { *pointer.add(i) } == 0)
        .ok_or_else(|| invalid("AppContainer path exceeds bound"))?;
    String::from_utf16(unsafe { std::slice::from_raw_parts(pointer, length) })
        .map_err(|_| invalid("Invalid AppContainer string"))
}
fn folder(sid: &str) -> io::Result<(PathBuf, WindowsPinnedDirectory)> {
    let text = wide(OsStr::new(sid))?;
    let mut pointer = null_mut();
    let result = unsafe { GetAppContainerFolderPath(text.as_ptr(), &mut pointer) };
    let allocation = ComAllocation(pointer);
    hresult(result)?;
    let path = PathBuf::from(read_wide(allocation.0)?);
    let pin = WindowsPinnedDirectory::open_existing(&path).map_err(protection)?;
    Ok((path, pin))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Folder {
    path: PathBuf,
    identity: WindowsFileIdentity,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum State {
    Creating,
    Bound,
    Deleting,
    Deleted,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    name: String,
    mode: ProfileMode,
    canonical_root: String,
    root_digest: [u8; 32],
    root_identity: WindowsFileIdentity,
    sid: String,
    state: State,
    folder: Option<Folder>,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    schema_version: u32,
    profiles: BTreeMap<String, Record>,
}
impl Ledger {
    fn empty() -> Self {
        Self {
            schema_version: 1,
            profiles: BTreeMap::new(),
        }
    }
    fn validate(&self, namespace: Namespace) -> io::Result<()> {
        if self.schema_version != 1 || self.profiles.len() > MAX_PROFILES {
            return Err(invalid("Unsupported profile ledger schema or capacity"));
        }
        for (name, record) in &self.profiles {
            if name != &record.name
                || name != &profile_name(namespace, record.mode, &record.root_digest)
                || Sha256::digest(record.canonical_root.as_bytes())[..] != record.root_digest
                || !record.canonical_root.starts_with("\\\\?\\")
                || !record.root_identity.is_valid()
                || !record.sid.starts_with("S-1-15-2-")
                || record.sid.len() > 184
                || !record
                    .sid
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'-' || b == b'S')
                || (record.state == State::Creating) != record.folder.is_none()
                || record
                    .folder
                    .as_ref()
                    .is_some_and(|f| !f.identity.is_valid() || !f.path.is_absolute())
            {
                return Err(invalid("Profile ledger binding is invalid"));
            }
            let path = record
                .canonical_root
                .strip_prefix("\\\\?\\")
                .ok_or_else(|| invalid("Invalid ledger root"))?;
            polaris_auth::protection::validate_windows_absolute_path(Path::new(path))
                .map_err(|_| invalid("Invalid ledger root"))?;
        }
        Ok(())
    }
}
pub(super) struct Storage {
    pin: WindowsPinnedDirectory,
    directory: WindowsFamilyDirectory,
    _lock: WindowsFamilyFile,
    name: &'static str,
    activity: Mutex<Activity>,
}
#[derive(Default)]
struct Activity {
    jobs: usize,
    mutating: bool,
}
impl Storage {
    pub(super) fn canonical(&self) -> io::Result<String> {
        canonical(&self.pin)
    }
    pub(super) fn identity(&self) -> WindowsFileIdentity {
        self.directory.identity()
    }
    pub(super) fn inspect(path: &Path, name: &str) -> io::Result<Option<(Vec<u8>, Version)>> {
        let directory = match WindowsFamilyDirectory::open_existing(path) {
            Ok(directory) => directory,
            Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(protection(e)),
        };
        Self::read_bound(&directory, name)
    }
    fn open(path: &Path) -> io::Result<Self> {
        Self::open_named(path, LEDGER, LOCK)
    }
    pub(super) fn open_named(
        path: &Path,
        name: &'static str,
        lock_name: &'static str,
    ) -> io::Result<Self> {
        let directory = WindowsFamilyDirectory::open_existing(path).map_err(protection)?;
        let lock = match directory.open_file(OsStr::new(lock_name), true, false) {
            Ok(file) => file,
            Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                let file = directory
                    .open_file(OsStr::new(lock_name), true, true)
                    .map_err(protection)?;
                file.sync_all()?;
                directory.sync_all().map_err(protection)?;
                file
            }
            Err(e) => return Err(protection(e)),
        };
        lock.try_lock()
            .map_err(|e| invalid(&format!("Profile ledger owner is busy: {e}")))?;
        directory.revalidate().map_err(protection)?;
        Ok(Self {
            pin: WindowsPinnedDirectory::open_existing(path).map_err(protection)?,
            directory,
            _lock: lock,
            name,
            activity: Mutex::new(Activity::default()),
        })
    }
    pub(super) fn read(&self) -> io::Result<Option<(Vec<u8>, Version)>> {
        self.directory.revalidate().map_err(protection)?;
        self._lock.version()?;
        Self::read_bound(&self.directory, self.name)
    }
    fn read_bound(
        directory: &WindowsFamilyDirectory,
        name: &str,
    ) -> io::Result<Option<(Vec<u8>, Version)>> {
        directory.revalidate().map_err(protection)?;
        let mut file = match directory.open_mutable_file(OsStr::new(name)) {
            Ok(file) => file,
            Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(protection(e)),
        };
        let version = file.version()?;
        if version.1 > MAX_BYTES {
            return Err(invalid("Profile ledger exceeds 1 MiB"));
        }
        let mut bytes = Vec::new();
        (&mut file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != version.1 || file.version()? != version {
            return Err(invalid("Profile ledger changed while reading"));
        }
        directory.revalidate().map_err(protection)?;
        Ok(Some((bytes, version)))
    }
    pub(super) fn publish<T: Serialize>(
        &self,
        ledger: &T,
        expected: &Option<(Vec<u8>, Version)>,
    ) -> io::Result<Option<(Vec<u8>, Version)>> {
        if self.read()? != *expected {
            return Err(invalid("Profile ledger generation changed"));
        }
        let bytes = serde_json::to_vec(ledger)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid("Profile ledger exceeds 1 MiB"));
        }
        let temporary = OsString::from(format!(
            "{}-{}-{}.tmp",
            self.name,
            std::process::id(),
            TEMPORARY.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = self
            .directory
            .open_file(&temporary, true, true)
            .map_err(protection)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        self.directory
            .replace(&temporary, OsStr::new(self.name))
            .map_err(protection)?;
        self.directory.sync_all().map_err(protection)?;
        let readback = self.read()?;
        if readback.as_ref().map(|(body, _)| body) != Some(&bytes) {
            return Err(invalid("Profile ledger publication readback mismatch"));
        }
        Ok(readback)
    }
}

/// An exclusive private ledger owner. A bound profile retains this owner through
/// its process job and any pending cleanup; no child can outlive its capability.
pub struct ProfileLedger {
    storage: Arc<Storage>,
    ledger: Ledger,
    snapshot: Option<(Vec<u8>, Version)>,
    namespace: Namespace,
}
impl ProfileLedger {
    pub fn resolve(&self, binding: &ProfileBinding) -> Result<BoundProfile, SandboxError> {
        (|| -> io::Result<BoundProfile> {
            if self.storage.read()? != self.snapshot {
                return Err(invalid("Profile ledger generation changed"));
            }
            let record = self
                .ledger
                .profiles
                .get(&binding.name)
                .ok_or_else(|| invalid("Unknown profile binding"))?;
            if record.state != State::Bound {
                return Err(invalid("Profile is not bound"));
            }
            let bound = self.bind(
                Root::open(Path::new(&record.canonical_root))?,
                record.clone(),
            )?;
            if bound.binding()? != *binding {
                return Err(invalid("Stored profile generation differs"));
            }
            Ok(bound)
        })()
        .map_err(enforced)
    }
    pub fn delete_unreferenced(
        &mut self,
        binding: &ProfileBinding,
        journal: &super::grants::GrantJournal,
    ) -> Result<(), SandboxError> {
        preflight()?;
        (|| -> io::Result<()> {
            if Arc::strong_count(&self.storage) != 1
                || self.storage.identity() != journal.state_identity()
            {
                return Err(invalid(
                    "Profile still leased or journal belongs to another state",
                ));
            }
            journal.require_profile_unused(binding)?;
            if self.storage.read()? != self.snapshot {
                return Err(invalid("Profile ledger changed before deletion"));
            }
            let mut row = self
                .ledger
                .profiles
                .get(&binding.name)
                .cloned()
                .ok_or_else(|| invalid("Unknown profile"))?;
            if row.mode != binding.mode
                || row.root_digest != binding.root_digest
                || row.root_identity != binding.root_identity
                || row.sid != binding.sid
                || row.folder.as_ref().map(|folder| folder.identity)
                    != Some(binding.folder_identity)
                || Sid::derive(&row.name)?.text()? != row.sid
            {
                return Err(invalid("Profile deletion binding differs"));
            }
            match row.state {
                State::Bound => {
                    let bound = self.resolve(binding).map_err(|e| invalid(&e.to_string()))?;
                    bound.verify()?;
                    drop(bound);
                    row.state = State::Deleting;
                    self.ledger.profiles.insert(row.name.clone(), row.clone());
                    self.save()?;
                }
                State::Deleting => {
                    let root = Root::open(Path::new(&row.canonical_root))?;
                    if root.pin.identity() != row.root_identity
                        || root.canonical != row.canonical_root
                    {
                        return Err(invalid("Deleting profile root changed"));
                    }
                }
                State::Deleted => return Ok(()),
                State::Creating => {
                    return Err(invalid(
                        "Unconfirmed profile creation cannot authorize deletion",
                    ));
                }
            }
            match folder(&row.sid) {
                Ok((path, pin)) => {
                    if row.folder.as_ref()
                        != Some(&Folder {
                            path,
                            identity: pin.identity(),
                        })
                    {
                        return Err(invalid("Deleting profile generation changed"));
                    }
                }
                // Folder loss is not proof that OS registration was removed.
                // Retain Deleting and never delete an unknown generation by name.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(invalid(
                        "Deleting profile folder is absent; cleanup remains unconfirmed",
                    ));
                }
                Err(error) => return Err(error),
            };
            let name = wide(OsStr::new(&row.name))?;
            hresult(unsafe {
                windows_sys::Win32::Security::Isolation::DeleteAppContainerProfile(name.as_ptr())
            })?;
            match folder(&row.sid) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                _ => return Err(invalid("Profile deletion is unconfirmed")),
            }
            row.state = State::Deleted;
            self.ledger.profiles.insert(row.name.clone(), row);
            self.save()
        })()
        .map_err(enforced)
    }
    pub fn open(state_directory: &Path) -> Result<Self, SandboxError> {
        preflight()?; // Before lock creation, Prepared intent, profile or ACL changes.
        Self::open_inner(state_directory, Namespace::Product).map_err(enforced)
    }
    fn open_inner(path: &Path, namespace: Namespace) -> io::Result<Self> {
        let storage = Arc::new(Storage::open(path)?);
        let snapshot = storage.read()?;
        let ledger = match &snapshot {
            Some((bytes, _)) => serde_json::from_slice(bytes)?,
            None => Ledger::empty(),
        };
        ledger.validate(namespace)?;
        Ok(Self {
            storage,
            ledger,
            snapshot,
            namespace,
        })
    }
    fn save(&mut self) -> io::Result<()> {
        self.ledger.validate(self.namespace)?;
        self.snapshot = self.storage.publish(&self.ledger, &self.snapshot)?;
        Ok(())
    }
    pub fn ensure(&mut self, root: &Path, mode: ProfileMode) -> Result<BoundProfile, SandboxError> {
        preflight()?;
        self.ensure_inner(root, mode).map_err(enforced)
    }
    fn ensure_inner(&mut self, path: &Path, mode: ProfileMode) -> io::Result<BoundProfile> {
        let root = Root::open(path)?;
        let name = profile_name(self.namespace, mode, &root.digest);
        if self.storage.read()? != self.snapshot {
            return Err(invalid("Profile ledger changed before admission"));
        }
        if let Some(record) = self.ledger.profiles.get(&name) {
            if record.root_identity != root.pin.identity()
                || record.canonical_root != root.canonical
                || record.root_digest != root.digest
                || record.mode != mode
            {
                return Err(invalid("Profile root binding changed; no repair performed"));
            }
            match record.state {
                State::Bound => return self.bind(root, record.clone()),
                State::Creating | State::Deleting => {
                    return Err(invalid(
                        "Profile ownership requires recovery; ambiguous profile is not adopted",
                    ));
                }
                State::Deleted => {}
            }
        } else if self.ledger.profiles.len() >= MAX_PROFILES {
            return Err(invalid("Profile ledger is full"));
        }
        let sid = Sid::derive(&name)?;
        let sid_text = sid.text()?;
        let mut record = Record {
            name: name.clone(),
            mode,
            canonical_root: root.canonical.clone(),
            root_digest: root.digest,
            root_identity: root.pin.identity(),
            sid: sid_text,
            state: State::Creating,
            folder: None,
        };
        self.ledger.profiles.insert(name.clone(), record.clone());
        self.save()?;
        root.pin.revalidate().map_err(protection)?;
        let wide_name = wide(OsStr::new(&name))?;
        let mut pointer = null_mut();
        // SAFETY: all name buffers are live; zero capabilities means no network capabilities.
        let result = unsafe {
            CreateAppContainerProfile(
                wide_name.as_ptr(),
                wide_name.as_ptr(),
                wide_name.as_ptr(),
                null(),
                0,
                &mut pointer,
            )
        };
        let allocation = SidAllocation(pointer);
        // ERROR_ALREADY_EXISTS is a refusal, including after an interrupted Creating intent.
        hresult(result)?;
        let created = Sid::copy(allocation.0)?;
        if created.text()? != record.sid {
            return Err(invalid("Created profile SID differs from intent"));
        }
        let (path, folder) = folder(&record.sid)?;
        record.folder = Some(Folder {
            path,
            identity: folder.identity(),
        });
        record.state = State::Bound;
        root.pin.revalidate().map_err(protection)?;
        self.ledger.profiles.insert(name, record.clone());
        self.save()?;
        self.bind(root, record)
    }
    fn bind(&self, root: Root, record: Record) -> io::Result<BoundProfile> {
        let sid = Sid::derive(&record.name)?;
        if sid.text()? != record.sid {
            return Err(invalid("Profile SID binding changed"));
        }
        let (path, folder) = folder(&record.sid)?;
        if record.folder.as_ref()
            != Some(&Folder {
                path,
                identity: folder.identity(),
            })
        {
            return Err(invalid(
                "Profile folder identity changed; no repair performed",
            ));
        }
        let profile = BoundProfile(Arc::new(Lease {
            storage: self.storage.clone(),
            namespace: self.namespace,
            record,
            root,
            folder,
            sid,
        }));
        profile.verify()?;
        Ok(profile)
    }
}
struct Lease {
    storage: Arc<Storage>,
    namespace: Namespace,
    record: Record,
    root: Root,
    folder: WindowsPinnedDirectory,
    sid: Sid,
}
pub(super) struct ProfileEnvironment {
    pub(super) temp: PathBuf,
    pub(super) local: PathBuf,
    pub(super) roaming: PathBuf,
    _temp_pin: WindowsPinnedDirectory,
    _roaming_pin: WindowsPinnedDirectory,
}
/// The retained binding and OS SID. Clone this into the process owner so the
/// ledger lock/root/profile pins stay live until the entire job is confirmed gone.
#[derive(Clone)]
pub struct BoundProfile(Arc<Lease>);
pub(super) struct ProfileJobLease {
    profile: BoundProfile,
}
impl Drop for ProfileJobLease {
    fn drop(&mut self) {
        let mut activity = super::lock(&self.profile.0.storage.activity);
        activity.jobs -= 1;
    }
}
pub(super) struct ProfileMutation {
    storage: Arc<Storage>,
}
impl Drop for ProfileMutation {
    fn drop(&mut self) {
        super::lock(&self.storage.activity).mutating = false;
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileBinding {
    pub name: String,
    pub mode: ProfileMode,
    pub root_digest: [u8; 32],
    pub root_identity: WindowsFileIdentity,
    pub sid: String,
    pub folder_identity: WindowsFileIdentity,
}
/// Child-side attestation, never profile ownership or creation authority. The
/// actual process token must separately match this derived SID. Disposable
/// fixture names have the same restriction semantics as product names.
pub(super) fn attest_helper_binding(
    root: &WindowsPinnedDirectory,
    binding: &ProfileBinding,
) -> io::Result<WindowsPinnedDirectory> {
    let canonical = canonical(root)?;
    let digest: [u8; 32] = Sha256::digest(canonical.as_bytes()).into();
    let product = profile_name(Namespace::Product, binding.mode, &digest);
    let fixture = format!("p.test.{}.{}", binding.mode.letter(), base32(&digest));
    if root.identity() != binding.root_identity
        || digest != binding.root_digest
        || (binding.name != product && binding.name != fixture)
        || Sid::derive(&binding.name)?.text()? != binding.sid
    {
        return Err(invalid("Helper root/profile binding differs"));
    }
    let (_, folder) = folder(&binding.sid)?;
    if folder.identity() != binding.folder_identity {
        return Err(invalid("Helper profile folder generation differs"));
    }
    Ok(folder)
}
impl BoundProfile {
    pub(super) fn state_identity(&self) -> WindowsFileIdentity {
        self.0.storage.identity()
    }
    pub(super) fn begin_mutation(&self) -> io::Result<ProfileMutation> {
        self.verify()?;
        let mut activity = super::lock(&self.0.storage.activity);
        if activity.jobs != 0 || activity.mutating {
            return Err(invalid("Profile has live children or an active mutation"));
        }
        activity.mutating = true;
        Ok(ProfileMutation {
            storage: self.0.storage.clone(),
        })
    }
    pub(super) fn begin_job(&self) -> io::Result<ProfileJobLease> {
        self.verify()?;
        let mut activity = super::lock(&self.0.storage.activity);
        if activity.mutating {
            return Err(invalid("Profile grant mutation is active"));
        }
        activity.jobs = activity
            .jobs
            .checked_add(1)
            .ok_or_else(|| invalid("Profile job capacity exceeded"))?;
        Ok(ProfileJobLease {
            profile: self.clone(),
        })
    }
    pub fn binding(&self) -> io::Result<ProfileBinding> {
        self.verify()?;
        Ok(ProfileBinding {
            name: self.name().to_owned(),
            mode: self.mode(),
            root_digest: self.0.record.root_digest,
            root_identity: self.0.record.root_identity,
            sid: self.0.record.sid.clone(),
            folder_identity: self.0.folder.identity(),
        })
    }
    pub(super) fn sid_bytes(&self) -> io::Result<Vec<u8>> {
        self.verify()?;
        let pointer = self.0.sid.pointer();
        let length = unsafe { GetLengthSid(pointer) } as usize;
        Ok(unsafe { std::slice::from_raw_parts(pointer.cast::<u8>(), length) }.to_vec())
    }
    pub fn name(&self) -> &str {
        &self.0.record.name
    }
    pub fn mode(&self) -> ProfileMode {
        self.0.record.mode
    }
    pub fn root(&self) -> &WindowsPinnedDirectory {
        &self.0.root.pin
    }
    pub fn local_app_data(&self) -> &Path {
        &self.0.record.folder.as_ref().expect("bound folder").path
    }
    pub fn canonical_root(&self) -> &Path {
        Path::new(&self.0.record.canonical_root)
    }
    pub fn verify(&self) -> io::Result<()> {
        let lease = &self.0;
        lease.root.pin.revalidate().map_err(protection)?;
        lease.folder.revalidate().map_err(protection)?;
        if canonical(&lease.root.pin)? != lease.record.canonical_root
            || lease.root.pin.identity() != lease.record.root_identity
            || lease.folder.identity()
                != lease
                    .record
                    .folder
                    .as_ref()
                    .ok_or_else(|| invalid("Missing profile folder binding"))?
                    .identity
            || lease.sid.text()? != lease.record.sid
        {
            return Err(invalid("Live profile binding changed"));
        }
        let (bytes, _) = lease
            .storage
            .read()?
            .ok_or_else(|| invalid("Profile ledger disappeared"))?;
        let ledger: Ledger = serde_json::from_slice(&bytes)?;
        ledger.validate(lease.namespace)?;
        if ledger.profiles.get(self.name()) != Some(&lease.record) {
            return Err(invalid("Profile ledger binding changed while in use"));
        }
        let (path, current) = folder(&lease.record.sid)?;
        if current.identity() != lease.folder.identity() || path != self.local_app_data() {
            return Err(invalid("Profile registration folder changed"));
        }
        Ok(())
    }
    pub(super) fn security_capabilities(
        &self,
    ) -> io::Result<windows_sys::Win32::Security::SECURITY_CAPABILITIES> {
        self.verify()?;
        Ok(windows_sys::Win32::Security::SECURITY_CAPABILITIES {
            AppContainerSid: self.0.sid.pointer(),
            Capabilities: null_mut(),
            CapabilityCount: 0,
            Reserved: 0,
        })
    }
    pub(super) fn environment(&self) -> io::Result<ProfileEnvironment> {
        self.verify()?;
        let child = |name: &str| -> io::Result<(PathBuf, WindowsPinnedDirectory)> {
            let path = self.local_app_data().join(name);
            let pin = match self.0.folder.child(OsStr::new(name)) {
                Ok(pin) => pin,
                Err(AuthError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    // Every ancestor is retained/no-follow/nonmovable. Creation
                    // cannot traverse a substituted parent; the final child is
                    // admitted with a relative no-follow native pin below.
                    match std::fs::create_dir(&path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e),
                    }
                    self.0.folder.child(OsStr::new(name)).map_err(protection)?
                }
                Err(error) => return Err(protection(error)),
            };
            Ok((path, pin))
        };
        let (temp, temp_pin) = child("Temp")?;
        let (roaming, roaming_pin) = child("RoamingState")?;
        self.verify()?;
        Ok(ProfileEnvironment {
            temp,
            local: self.local_app_data().to_owned(),
            roaming,
            _temp_pin: temp_pin,
            _roaming_pin: roaming_pin,
        })
    }
}

#[cfg(test)]
pub(super) mod tests;
