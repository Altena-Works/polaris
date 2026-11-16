//! Native credential storage. Product installation is explicit and host-owned;
//! ordinary calls keep refusing until the host installs its entry verifier.
use crate::{
    AuthError,
    protection::{
        WindowsFamilyDirectory, WindowsFamilyFile, WindowsFileIdentity, WindowsPinnedDirectory,
        WindowsPrivateRoot, trusted_windows_user_home,
    },
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    io::{Read, Seek, SeekFrom, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

const MAX_BODY: usize = 1024 * 1024;
const MAX_IDENTITIES: usize = 65_536;
const LOCK: &str = "auth-store.lock";

#[derive(Clone, Copy)]
pub(crate) enum Store {
    Credentials,
    ApiKey,
    DecisionKey,
}
impl Store {
    fn name(self) -> &'static str {
        match self {
            Self::Credentials => "auth.json",
            Self::ApiKey => "api_key.json",
            Self::DecisionKey => "decision_keys.json",
        }
    }
    fn temporary(self) -> String {
        format!("{}.tmp", self.name())
    }
}

/// Metadata only: no digest or bytes of a secret enter a confirmation receipt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WindowsCredentialVersion {
    identity: WindowsFileIdentity,
    bytes: u64,
    last_write: i64,
    changed: i64,
}
impl WindowsCredentialVersion {
    pub(crate) fn of(file: &WindowsFamilyFile) -> Result<Self, AuthError> {
        let (identity, bytes, last_write, changed) = file.version()?;
        Ok(Self {
            identity,
            bytes,
            last_write,
            changed,
        })
    }
    fn native(&self) -> (WindowsFileIdentity, u64, i64, i64) {
        (self.identity, self.bytes, self.last_write, self.changed)
    }
}

#[derive(Default)]
struct State {
    // Retain old identities after replacement/deletion for reader protection.
    identities: BTreeSet<WindowsFileIdentity>,
    paths: BTreeSet<PathBuf>,
    failed: bool,
}
impl State {
    fn remember(&mut self, file: &WindowsFamilyFile) -> Result<(), AuthError> {
        self.remember_id(file.identity()?)
    }
    fn remember_id(&mut self, id: WindowsFileIdentity) -> Result<(), AuthError> {
        if self.failed {
            return Err(AuthError::Protection);
        }
        if !id.is_valid() {
            self.failed = true;
            return Err(AuthError::Protection);
        }
        if !self.identities.contains(&id) {
            if self.identities.len() == MAX_IDENTITIES {
                self.failed = true;
                return Err(AuthError::Protection);
            }
            self.identities.insert(id);
        }
        Ok(())
    }
    fn register(&mut self, path: &Path) -> Result<(), AuthError> {
        if self.failed {
            return Err(AuthError::Protection);
        }
        let path = registered_path(path)?;
        if !self.paths.contains(&path) && self.paths.len() == 4096 {
            self.failed = true;
            return Err(AuthError::Protection);
        }
        self.paths.insert(path.clone());
        let Some(parent) = path.parent() else {
            return Err(AuthError::Protection);
        };
        let directory = match WindowsPinnedDirectory::open_existing(parent) {
            Ok(directory) => directory,
            Err(error) if missing(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        match directory.open_file(path.file_name().ok_or(AuthError::Protection)?) {
            Ok(file) => self.remember_id(file.identity()),
            Err(error) if missing(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

struct Owner {
    home: WindowsPinnedDirectory,
    root: WindowsFamilyDirectory,
    root_path: PathBuf,
    verify_entry: fn() -> Result<(), AuthError>,
    state: Mutex<State>,
}

fn missing(error: &AuthError) -> bool {
    matches!(error, AuthError::Io(error) if error.kind() == std::io::ErrorKind::NotFound)
}

impl Owner {
    fn open(
        home_path: &Path,
        verify_entry: fn() -> Result<(), AuthError>,
    ) -> Result<Self, AuthError> {
        verify_entry()?;
        let home = WindowsPinnedDirectory::open_existing(home_path)?;
        let root_path = home_path.join(".polaris");
        let pin = match home.child(OsStr::new(".polaris")) {
            Ok(pin) => pin,
            Err(error) if missing(&error) => {
                match WindowsPrivateRoot::create_child(&home, OsStr::new(".polaris")) {
                    Ok(root) => root.directory().clone(),
                    Err(AuthError::Io(error))
                        if error.kind() == std::io::ErrorKind::AlreadyExists =>
                    {
                        home.child(OsStr::new(".polaris"))?
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        let root = WindowsFamilyDirectory::open_existing(&root_path)?;
        if root.identity() != pin.identity() {
            return Err(AuthError::Protection);
        }
        let owner = Self {
            home,
            root,
            root_path,
            verify_entry,
            state: Mutex::new(State::default()),
        };
        owner.verify()?;
        Ok(owner)
    }

    fn verify(&self) -> Result<(), AuthError> {
        (self.verify_entry)()?;
        self.home.revalidate()?;
        self.root.revalidate()
    }

    fn path(&self, store: Store) -> PathBuf {
        self.root_path.join(store.name())
    }

    fn select(&self, store: Store, selected: &Path) -> Result<(), AuthError> {
        Self::same_path(&self.path(store), selected)
    }

    fn same_path(expected: &Path, selected: &Path) -> Result<(), AuthError> {
        // Paths are selectors only. All actual I/O is relative to the retained
        // root; aliases, extra components and alternate stores cannot redirect it.
        fn selector(path: &Path) -> Result<Vec<u16>, AuthError> {
            let text = path.to_str().ok_or(AuthError::Protection)?;
            let plain = text.strip_prefix(r"\\?\").unwrap_or(text);
            crate::protection::validate_windows_absolute_path(Path::new(plain))
                .map_err(|_| AuthError::Protection)?;
            Ok(OsStr::new(plain).encode_wide().collect())
        }
        let a = selector(expected)?;
        let b = selector(selected)?;
        if a.len() > 32_767
            || b.len() > 32_767
            || unsafe {
                CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
            } != CSTR_EQUAL
        {
            return Err(AuthError::Protection);
        }
        Ok(())
    }

    fn optional(&self, name: &str) -> Result<Option<WindowsFamilyFile>, AuthError> {
        match self.root.open_mutable_file(OsStr::new(name)) {
            Ok(file) => Ok(Some(file)),
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn run<T>(
        &self,
        action: impl FnOnce(&mut State) -> Result<T, AuthError>,
    ) -> Result<T, AuthError> {
        let mut state = self.state.lock().map_err(|_| AuthError::Protection)?;
        if state.failed {
            return Err(AuthError::Protection);
        }
        if let Err(error) = self.verify() {
            state.failed = true;
            return Err(error);
        }
        let lock = match self.root.open_file(OsStr::new(LOCK), true, false) {
            Ok(file) => file,
            Err(error) if missing(&error) => {
                match self.root.open_file(OsStr::new(LOCK), true, true) {
                    Ok(file) => file,
                    Err(AuthError::Io(error))
                        if error.kind() == std::io::ErrorKind::AlreadyExists =>
                    {
                        self.root.open_file(OsStr::new(LOCK), true, false)?
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        state.remember(&lock)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(AuthError::Busy),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        // Closing both owned handles releases the OS lock even on an error or
        // panic. No detached descriptor can keep a stale lock alive.
        let result = self.verify().and_then(|()| action(&mut state));
        let verified = self.verify();
        if verified.is_err() {
            state.failed = true;
        }
        let released = lock.unlock();
        drop(lock);
        let value = result?;
        verified?;
        released?;
        Ok(value)
    }

    fn save<T: Serialize>(
        &self,
        store: Store,
        value: &T,
        diagnostic: &'static str,
    ) -> Result<(), AuthError> {
        let body =
            serde_json::to_vec_pretty(value).map_err(|_| AuthError::Decode(diagnostic.into()))?;
        if body.len() > MAX_BODY {
            return Err(AuthError::Protection);
        }
        self.run(|state| {
            // Validate the destination before creating or truncating a staging
            // file. A loose, aliased or shared target is never repaired.
            let target = self.optional(store.name())?;
            if let Some(file) = &target {
                state.remember(file)?;
            }
            let temporary = store.temporary();
            let mut file = match self.root.open_file(OsStr::new(&temporary), true, false) {
                Ok(file) => file,
                Err(error) if missing(&error) => {
                    self.root.open_file(OsStr::new(&temporary), true, true)?
                }
                Err(error) => return Err(error),
            };
            state.remember(&file)?;
            let staged = file.identity()?;
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&body)?;
            file.sync_all()?;
            drop(file);
            self.verify()?;
            let snapshot = self.root.open_mutable_file(OsStr::new(&temporary))?;
            let version = snapshot.version()?;
            if version.0 != staged {
                return Err(AuthError::Protection);
            }
            self.root.replace_exact_version(
                OsStr::new(&temporary),
                OsStr::new(store.name()),
                version,
            )?;
            drop(target);
            self.root.sync_all()?;
            let published = self
                .root
                .open_file(OsStr::new(store.name()), false, false)?;
            if published.identity()? != staged {
                return Err(AuthError::Protection);
            }
            state.remember(&published)
        })
    }

    fn load<T: DeserializeOwned>(
        &self,
        store: Store,
        diagnostic: &'static str,
    ) -> Result<Option<T>, AuthError> {
        self.run(|state| {
            let Some(mut file) = self.optional(store.name())? else {
                return Ok(None);
            };
            state.remember(&file)?;
            let before = WindowsCredentialVersion::of(&file)?;
            if before.bytes > MAX_BODY as u64 {
                return Err(AuthError::Protection);
            }
            let mut body = Vec::new();
            (&mut file)
                .take((MAX_BODY + 1) as u64)
                .read_to_end(&mut body)?;
            if body.len() > MAX_BODY || WindowsCredentialVersion::of(&file)? != before {
                return Err(AuthError::Protection);
            }
            serde_json::from_slice(&body)
                .map(Some)
                .map_err(|_| AuthError::Decode(diagnostic.into()))
        })
    }

    fn version(&self) -> Result<Option<WindowsCredentialVersion>, AuthError> {
        self.run(|state| {
            let Some(file) = self.optional(Store::Credentials.name())? else {
                return Ok(None);
            };
            state.remember(&file)?;
            WindowsCredentialVersion::of(&file).map(Some)
        })
    }

    fn delete(&self, expected: Option<&WindowsCredentialVersion>) -> Result<bool, AuthError> {
        self.run(|state| {
            let Some(file) = self.optional(Store::Credentials.name())? else {
                return if expected.is_some() {
                    Err(AuthError::Denied("stale_credential_store".into()))
                } else {
                    Ok(false)
                };
            };
            state.remember(&file)?;
            let actual = WindowsCredentialVersion::of(&file)?;
            if expected.is_some_and(|expected| *expected != actual) {
                return Err(AuthError::Denied("stale_credential_store".into()));
            }
            drop(file);
            self.verify()?;
            self.root.unlink_file_exact_version(
                OsStr::new(Store::Credentials.name()),
                actual.native(),
            )?;
            self.root.sync_all()?;
            Ok(true)
        })
    }
}

static CURRENT: OnceLock<Arc<Owner>> = OnceLock::new();

/// Install from the actual OS home after host entry admission, before any
/// credential access. The verifier must be the retained host entry owner's
/// check, never a value obtained from argv, environment or model output.
/// The CLI calls this only for admitted credential commands, after validating
/// arguments; static and unsupported commands do not initialize storage.
pub fn initialize(verify_entry: fn() -> Result<(), AuthError>) -> Result<(), AuthError> {
    if let Some(owner) = CURRENT.get() {
        return owner.verify();
    }
    verify_entry()?;
    let home = trusted_windows_user_home().map_err(|_| AuthError::Protection)?;
    let owner = Arc::new(Owner::open(&home, verify_entry)?);
    CURRENT.set(owner).map_err(|_| AuthError::Protection)
}

fn selected(store: Store, path: &Path) -> Result<&'static Owner, AuthError> {
    let owner = current_owner()?;
    owner.select(store, path)?;
    owner.verify()?;
    Ok(owner)
}

/// Verify the fixed credential destination before browser or token side effects.
pub(crate) fn admit_credentials_path(path: &Path) -> Result<(), AuthError> {
    let owner = selected(Store::Credentials, path)?;
    let mut state = owner.state.lock().map_err(|_| AuthError::Protection)?;
    if state.failed {
        return Err(AuthError::Protection);
    }
    // Metadata only, without creating a lock or reading credential bytes.
    for name in [
        Store::Credentials.name(),
        &Store::Credentials.temporary(),
        LOCK,
    ] {
        if let Some(file) = owner.optional(name).map_err(|_| AuthError::Protection)? {
            state.remember(&file)?;
        }
    }
    owner.verify()
}

pub(crate) fn default_path(store: Store) -> Result<PathBuf, AuthError> {
    let owner = current_owner()?;
    Ok(owner.path(store))
}
pub(crate) fn save<T: Serialize>(
    store: Store,
    path: &Path,
    value: &T,
    diagnostic: &'static str,
) -> Result<(), AuthError> {
    selected(store, path)?.save(store, value, diagnostic)
}
pub(crate) fn load<T: DeserializeOwned>(
    store: Store,
    path: &Path,
    diagnostic: &'static str,
) -> Result<Option<T>, AuthError> {
    selected(store, path)?.load(store, diagnostic)
}
pub(crate) fn version(path: &Path) -> Result<Option<WindowsCredentialVersion>, AuthError> {
    selected(Store::Credentials, path)?.version()
}
pub(crate) fn delete(
    path: &Path,
    expected: Option<&WindowsCredentialVersion>,
) -> Result<bool, AuthError> {
    selected(Store::Credentials, path)?.delete(expected)
}

fn current_owner() -> Result<&'static Owner, AuthError> {
    let owner = CURRENT.get().ok_or(AuthError::Protection)?;
    owner.verify()?;
    if owner
        .state
        .lock()
        .map_err(|_| AuthError::Protection)?
        .failed
    {
        return Err(AuthError::Protection);
    }
    Ok(owner)
}

pub(crate) fn trusted_home() -> Result<PathBuf, AuthError> {
    Ok(current_owner()?
        .root_path
        .parent()
        .ok_or(AuthError::Protection)?
        .to_owned())
}

pub(crate) fn root(home: &Path) -> Result<&'static WindowsFamilyDirectory, AuthError> {
    let owner = current_owner()?;
    Owner::same_path(owner.root_path.parent().ok_or(AuthError::Protection)?, home)?;
    Ok(&owner.root)
}

pub(crate) fn verify_current() -> Result<(), AuthError> {
    current_owner().map(|_| ())
}

pub(crate) fn merge_native_identities(
    ids: &std::collections::BTreeSet<WindowsFileIdentity>,
) -> Result<(), AuthError> {
    let owner = current_owner()?;
    let mut state = owner.state.lock().map_err(|_| AuthError::Protection)?;
    for id in ids {
        state.remember_id(*id)?;
    }
    Ok(())
}

pub(crate) fn registered_path(path: &Path) -> Result<PathBuf, AuthError> {
    let text = path.to_str().ok_or(AuthError::Protection)?;
    let plain = text.strip_prefix(r"\\?\").unwrap_or(text);
    crate::protection::validate_windows_absolute_path(Path::new(plain))
        .map_err(|_| AuthError::Protection)?;
    if plain.len() > 16_384 {
        return Err(AuthError::Protection);
    }
    Ok(PathBuf::from(format!(r"\\?\{plain}")))
}
pub(crate) fn paths_equal(left: &Path, right: &Path) -> Result<bool, AuthError> {
    let left: Vec<u16> = registered_path(left)?.as_os_str().encode_wide().collect();
    let right: Vec<u16> = registered_path(right)?.as_os_str().encode_wide().collect();
    Ok(unsafe {
        CompareStringOrdinal(
            left.as_ptr(),
            left.len() as i32,
            right.as_ptr(),
            right.len() as i32,
            1,
        )
    } == CSTR_EQUAL)
}

fn protection_lock() -> Result<(&'static Owner, MutexGuard<'static, State>), AuthError> {
    let owner = current_owner()?;
    let state = owner.state.lock().map_err(|_| AuthError::Protection)?;
    if state.failed {
        return Err(AuthError::Protection);
    }
    Ok((owner, state))
}
pub(crate) fn protect_path(path: &Path) -> Result<(), AuthError> {
    let (owner, mut state) = protection_lock()?;
    state.register(path)?;
    owner.verify()
}

pub struct WindowsStoreProtectionGuard {
    owner: &'static Owner,
    state: MutexGuard<'static, State>,
}
impl WindowsStoreProtectionGuard {
    pub fn remember_file(&mut self, file: &std::fs::File) -> Result<(), AuthError> {
        self.owner.verify()?;
        self.state
            .remember_id(WindowsFileIdentity::from_file(file)?)
    }
}
pub(crate) fn protect_store(path: &Path) -> Result<WindowsStoreProtectionGuard, AuthError> {
    let (owner, mut state) = protection_lock()?;
    state.register(path)?;
    state.register(&path.with_extension("json.tmp"))?;
    owner.verify()?;
    Ok(WindowsStoreProtectionGuard { owner, state })
}

pub(crate) fn with_snapshot<R>(
    account_ids: &BTreeSet<WindowsFileIdentity>,
    callback: impl FnOnce(&crate::protection::ProtectedPathsSnapshot) -> R,
) -> Result<R, AuthError> {
    let (owner, mut state) = protection_lock()?;
    for id in account_ids {
        state.remember_id(*id)?;
    }
    for path in [
        owner.root_path.join("auth.json"),
        owner.root_path.join("api_key.json"),
        owner.root_path.join("decision_keys.json"),
        owner.root_path.join("mcp").join("servers.json"),
        owner.root_path.join("mcp").join("secrets.json"),
        owner.root_path.join("mcp").join("catalog.json"),
        owner.root_path.join("mcp").join("owner.lock"),
    ] {
        state.register(&path)?;
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(".tmp");
        state.register(Path::new(&temporary))?;
    }
    let mut paths = state.paths.clone();
    if paths.len() == 4096 {
        state.failed = true;
        return Err(AuthError::Protection);
    }
    paths.insert(registered_path(&owner.root_path.join("accounts"))?);
    for path in &state.paths.clone() {
        state.register(path)?;
    }
    let snapshot = crate::protection::ProtectedPathsSnapshot::windows(
        paths,
        state.identities.iter().copied().collect(),
    );
    owner.verify()?;
    let value = callback(&snapshot);
    owner.verify()?;
    Ok(value)
}

#[cfg(test)]
pub(crate) fn install_test_home(home: &Path) -> Result<(), AuthError> {
    install_test_home_with_verifier(home, || Ok(()))
}

#[cfg(test)]
pub(crate) fn install_test_home_with_verifier(
    home: &Path,
    verify_entry: fn() -> Result<(), AuthError>,
) -> Result<(), AuthError> {
    if CURRENT.get().is_some() {
        root(home)?;
        return Ok(());
    }
    CURRENT
        .set(Arc::new(Owner::open(home, verify_entry)?))
        .map_err(|_| AuthError::Protection)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Credentials;
    use serde_json::{Value, json};
    use std::{
        fs,
        os::windows::process::CommandExt,
        process::Command,
        sync::atomic::{AtomicBool, Ordering},
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    struct Fixture {
        dir: tempfile::TempDir,
        home: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let mut builder = tempfile::Builder::new();
            builder.prefix("m2-auth-");
            let dir = match std::env::var_os("POLARIS_WINDOWS_TEST_ROOT") {
                Some(root) => builder.tempdir_in(root),
                None => builder.tempdir(),
            }
            .unwrap();
            let home = dir.path().join("home");
            fs::create_dir(&home).unwrap();
            Self { dir, home }
        }
        fn owner(&self) -> Owner {
            Owner::open(&self.home, verified).unwrap()
        }
    }
    fn verified() -> Result<(), AuthError> {
        Ok(())
    }
    fn sample() -> Credentials {
        Credentials {
            access_token: "dummy-access".into(),
            refresh_token: "dummy-refresh".into(),
            account_id: "dummy-account".into(),
            expires_at: None,
        }
    }
    fn save(owner: &Owner, store: Store, value: &Value) -> Result<(), AuthError> {
        owner.save(store, value, "fixture serialization failed")
    }
    fn load(owner: &Owner, store: Store) -> Option<Value> {
        owner.load(store, "fixture decode failed").unwrap()
    }
    fn seed(owner: &Owner, store: Store, value: &Value) {
        let mut file = owner
            .root
            .open_file(OsStr::new(store.name()), true, true)
            .unwrap();
        file.write_all(&serde_json::to_vec(value).unwrap()).unwrap();
        file.sync_all().unwrap();
    }
    fn public_child(fixture: &Fixture, mode: &str) {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "windows_store::tests::windows_m2_store_public_apis_survive_process_restart",
                "--test-threads=1",
            ])
            .env("POLARIS_M2_STORE_CHILD", mode)
            .env("POLARIS_M2_STORE_HOME", &fixture.home)
            .env("HOME", fixture.dir.path().join("forged-home"))
            .env("USERPROFILE", fixture.dir.path().join("forged-profile"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success()
                && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "fixture child {mode} failed: {}{}",
            stdout,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn windows_m2_store_existing_private_files_load_through_public_apis_in_fresh_process() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        seed(
            &owner,
            Store::Credentials,
            &serde_json::to_value(sample()).unwrap(),
        );
        seed(&owner, Store::ApiKey, &json!({"key":"dummy-api"}));
        seed(&owner, Store::DecisionKey, &json!({"jev":"dummy-decider"}));
        drop(owner);
        public_child(&fixture, "read");
        public_child(&fixture, "read");
    }

    #[test]
    fn windows_m2_store_existing_private_credential_exact_delete_and_stale_confirmation() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        seed(&owner, Store::Credentials, &json!({"dummy":1}));
        let before = owner.version().unwrap().unwrap();
        let mut file = owner
            .root
            .open_file(OsStr::new("auth.json"), true, false)
            .unwrap();
        file.set_len(0).unwrap();
        file.write_all(b"{\"dummy\":\"updated fixture bytes\"}")
            .unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(matches!(
            owner.delete(Some(&before)),
            Err(AuthError::Denied(_))
        ));
        assert_eq!(
            load(&owner, Store::Credentials),
            Some(json!({"dummy":"updated fixture bytes"}))
        );
        let updated = owner.version().unwrap().unwrap();
        assert!(owner.delete(Some(&updated)).unwrap());
        assert_eq!(load(&owner, Store::Credentials), None);
    }

    #[test]
    fn windows_m2_store_all_three_schemas_round_trip_and_replace() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        for (store, value) in [
            (Store::Credentials, serde_json::to_value(sample()).unwrap()),
            (Store::ApiKey, json!({"key":"dummy-api"})),
            (Store::DecisionKey, json!({"jev":"dummy-decider"})),
        ] {
            assert_eq!(load(&owner, store), None);
            save(&owner, store, &value).unwrap();
            assert_eq!(load(&owner, store), Some(value));
            let replacement = json!({"replacement":"dummy"});
            save(&owner, store, &replacement).unwrap();
            assert_eq!(load(&owner, store), Some(replacement));
            assert!(!owner.root_path.join(store.temporary()).exists());
        }
        drop(owner);
        let reopened = fixture.owner();
        assert_eq!(
            load(&reopened, Store::ApiKey),
            Some(json!({"replacement":"dummy"}))
        );
    }

    #[test]
    fn windows_m2_store_native_publication_stages_preserve_written_bytes() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let mut file = owner
            .root
            .open_file(OsStr::new("auth.json.tmp"), true, true)
            .expect("native staging create");
        file.write_all(b"{\"fixture\":true}")
            .expect("native staging write");
        file.sync_all().expect("native staging flush");
        drop(file);
        owner
            .root
            .replace(OsStr::new("auth.json.tmp"), OsStr::new("auth.json"))
            .expect("native directory-relative publication");
        owner.root.sync_all().expect("native directory durability");
        let mut reopened = owner
            .root
            .open_file(OsStr::new("auth.json"), false, false)
            .expect("native publication reopen");
        let mut body = Vec::new();
        reopened
            .read_to_end(&mut body)
            .expect("native publication readback");
        assert_eq!(body, b"{\"fixture\":true}");
    }

    #[test]
    fn windows_m2_store_public_apis_survive_process_restart() {
        const CHILD: &str = "POLARIS_M2_STORE_CHILD";
        if let Some(mode) = std::env::var_os(CHILD) {
            let home = PathBuf::from(std::env::var_os("POLARIS_M2_STORE_HOME").unwrap());
            let root = PathBuf::from(std::env::var_os("POLARIS_WINDOWS_TEST_ROOT").unwrap())
                .canonicalize()
                .unwrap();
            assert!(home.canonicalize().unwrap().starts_with(root));
            assert!(
                CURRENT
                    .set(Arc::new(Owner::open(&home, verified).unwrap()))
                    .is_ok()
            );
            let auth = crate::store::default_path().unwrap();
            let api = crate::api_key::default_path().unwrap();
            let decider = crate::decision_key::default_path().unwrap();
            if mode == "write" {
                crate::store::save_to(&auth, &sample()).unwrap();
                crate::api_key::save_to(&api, "dummy-api").unwrap();
                crate::decision_key::save_jev_to(&decider, "dummy-decider").unwrap();
            } else if mode == "busy" {
                assert!(matches!(
                    crate::store::save_to(&auth, &sample()),
                    Err(AuthError::Busy)
                ));
                return;
            }
            assert_eq!(crate::store::load_from(&auth).unwrap(), Some(sample()));
            assert_eq!(
                crate::api_key::load_from(&api).unwrap().as_deref(),
                Some("dummy-api")
            );
            assert_eq!(
                crate::decision_key::load_jev_from(&decider)
                    .unwrap()
                    .as_deref(),
                Some("dummy-decider")
            );
            let identity = crate::store::credential_identity(&auth).unwrap().unwrap();
            let receipt = serde_json::to_value(identity).unwrap();
            assert_eq!(
                receipt["windows"]["identity"]["file_id"]
                    .as_array()
                    .unwrap()
                    .len(),
                16
            );
            assert!(receipt["windows"]["identity"]["volume"].as_u64().unwrap() > 0);
            return;
        }
        let fixture = Fixture::new();
        public_child(&fixture, "write");
        public_child(&fixture, "read");
        let owner = fixture.owner();
        let lock = owner.root.open_file(OsStr::new(LOCK), true, false).unwrap();
        lock.try_lock().unwrap();
        public_child(&fixture, "busy");
        lock.unlock().unwrap();
        drop(lock);
        public_child(&fixture, "read");
    }

    #[test]
    fn windows_m2_store_exact_logout_rejects_refreshed_version_and_preserves_bytes() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let first = json!({"dummy":"first"});
        let next = json!({"dummy":"next"});
        save(&owner, Store::Credentials, &first).unwrap();
        let old = owner.version().unwrap().unwrap();
        save(&owner, Store::Credentials, &next).unwrap();
        assert!(matches!(
            owner.delete(Some(&old)),
            Err(AuthError::Denied(_))
        ));
        assert_eq!(load(&owner, Store::Credentials), Some(next));
        let current = owner.version().unwrap().unwrap();
        assert!(owner.delete(Some(&current)).unwrap());
        assert_eq!(load(&owner, Store::Credentials), None);
        assert!(!owner.delete(None).unwrap());
        assert!(matches!(
            owner.delete(Some(&current)),
            Err(AuthError::Denied(_))
        ));
    }

    #[test]
    fn windows_m2_store_loose_root_and_target_are_refused_without_repair() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.home.join(".polaris")).unwrap();
        fs::write(fixture.home.join(".polaris/auth.json"), b"dummy-existing").unwrap();
        assert!(Owner::open(&fixture.home, verified).is_err());
        assert_eq!(
            fs::read(fixture.home.join(".polaris/auth.json")).unwrap(),
            b"dummy-existing"
        );
        let fixture = Fixture::new();
        let owner = fixture.owner();
        fs::write(owner.path(Store::Credentials), b"dummy-loose").unwrap();
        assert!(save(&owner, Store::Credentials, &json!({"new":"dummy"})).is_err());
        assert_eq!(
            fs::read(owner.path(Store::Credentials)).unwrap(),
            b"dummy-loose"
        );
        assert!(!owner.root_path.join("auth.json.tmp").exists());
    }

    #[test]
    fn windows_m2_store_loose_temporary_preserves_target_and_interrupted_bytes() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let old = json!({"old":"dummy"});
        save(&owner, Store::Credentials, &old).unwrap();
        fs::write(owner.root_path.join("auth.json.tmp"), b"dummy-interrupted").unwrap();
        assert!(save(&owner, Store::Credentials, &json!({"new":"dummy"})).is_err());
        assert_eq!(load(&owner, Store::Credentials), Some(old));
        assert_eq!(
            fs::read(owner.root_path.join("auth.json.tmp")).unwrap(),
            b"dummy-interrupted"
        );
    }

    #[test]
    fn windows_m2_store_hard_link_target_and_staging_aliases_are_refused() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let old = json!({"old":"dummy"});
        save(&owner, Store::Credentials, &old).unwrap();
        let alias = fixture.dir.path().join("target-alias");
        fs::hard_link(owner.path(Store::Credentials), &alias).unwrap();
        let bytes = fs::read(&alias).unwrap();
        assert!(save(&owner, Store::Credentials, &json!({"new":"dummy"})).is_err());
        assert_eq!(fs::read(&alias).unwrap(), bytes);
        fs::remove_file(&alias).unwrap();
        let mut temporary = owner
            .root
            .open_file(OsStr::new("auth.json.tmp"), true, true)
            .unwrap();
        temporary.write_all(b"dummy-staging").unwrap();
        drop(temporary);
        fs::hard_link(owner.root_path.join("auth.json.tmp"), &alias).unwrap();
        assert!(save(&owner, Store::Credentials, &json!({"new":"dummy"})).is_err());
        assert_eq!(load(&owner, Store::Credentials), Some(old));
        assert_eq!(fs::read(&alias).unwrap(), b"dummy-staging");
    }

    #[test]
    fn windows_m2_store_directory_target_is_not_replaced() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        fs::create_dir(owner.path(Store::Credentials)).unwrap();
        assert!(save(&owner, Store::Credentials, &json!({"new":"dummy"})).is_err());
        assert!(owner.path(Store::Credentials).is_dir());
        assert!(!owner.root_path.join("auth.json.tmp").exists());
    }

    #[test]
    fn windows_m2_store_corruption_and_size_limits_do_not_expose_fixture_data() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let file = owner
            .root
            .open_file(OsStr::new("api_key.json"), true, true)
            .unwrap();
        file.set_len((MAX_BODY + 1) as u64).unwrap();
        drop(file);
        assert!(matches!(
            owner.load::<Value>(Store::ApiKey, "bounded fixture error"),
            Err(AuthError::Protection)
        ));
        let mut file = owner
            .root
            .open_file(OsStr::new("decision_keys.json"), true, true)
            .unwrap();
        file.write_all(b"dummy-private-invalid-json").unwrap();
        drop(file);
        let error = owner
            .load::<Value>(Store::DecisionKey, "bounded fixture error")
            .unwrap_err();
        assert!(matches!(error, AuthError::Decode(_)));
        assert!(!error.to_string().contains("dummy-private"));
        assert_eq!(
            fs::read(owner.path(Store::DecisionKey)).unwrap(),
            b"dummy-private-invalid-json"
        );
    }

    #[test]
    fn windows_m2_store_owner_lock_is_busy_until_the_holder_releases_it() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let other = fixture.owner();
        let lock = owner.root.open_file(OsStr::new(LOCK), true, true).unwrap();
        lock.try_lock().unwrap();
        assert!(matches!(
            save(&other, Store::Credentials, &json!({"dummy":1})),
            Err(AuthError::Busy)
        ));
        assert!(!other.path(Store::Credentials).exists());
        lock.unlock().unwrap();
        drop(lock);
        save(&other, Store::Credentials, &json!({"dummy":1})).unwrap();
        assert_eq!(load(&other, Store::Credentials), Some(json!({"dummy":1})));
    }

    #[test]
    fn windows_m2_store_stale_private_temporary_is_never_automatically_published() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let mut file = owner
            .root
            .open_file(OsStr::new("auth.json.tmp"), true, true)
            .unwrap();
        file.write_all(b"dummy-interrupted").unwrap();
        drop(file);
        assert_eq!(load(&owner, Store::Credentials), None);
        assert_eq!(
            fs::read(owner.root_path.join("auth.json.tmp")).unwrap(),
            b"dummy-interrupted"
        );
        save(&owner, Store::Credentials, &json!({"fresh":"dummy"})).unwrap();
        assert_eq!(
            load(&owner, Store::Credentials),
            Some(json!({"fresh":"dummy"}))
        );
        assert!(!owner.root_path.join("auth.json.tmp").exists());
    }

    #[test]
    fn windows_m2_store_selectors_cannot_redirect_the_capability() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        let valid = owner.path(Store::Credentials);
        owner.select(Store::Credentials, &valid).unwrap();
        let text = valid.to_str().unwrap();
        owner
            .select(
                Store::Credentials,
                Path::new(text.strip_prefix(r"\\?\").unwrap_or(text)),
            )
            .unwrap();
        owner
            .select(Store::Credentials, &owner.root_path.join("AUTH.JSON"))
            .unwrap();
        for invalid in [
            fixture.home.join("auth.json"),
            valid.with_extension("json:stream"),
            owner.root_path.join("auth.json."),
            owner.root_path.join("auth.json "),
            owner.root_path.join("api_key.json"),
            owner.root_path.join("..\\auth.json"),
        ] {
            assert!(owner.select(Store::Credentials, &invalid).is_err());
        }
    }

    static ENTRY_OPEN: AtomicBool = AtomicBool::new(true);
    fn conditional_entry() -> Result<(), AuthError> {
        if ENTRY_OPEN.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(AuthError::Protection)
        }
    }
    #[test]
    fn windows_m2_store_entry_refusal_precedes_creation_and_stops_later_access() {
        let fixture = Fixture::new();
        ENTRY_OPEN.store(false, Ordering::Release);
        assert!(Owner::open(&fixture.home, conditional_entry).is_err());
        assert!(!fixture.home.join(".polaris").exists());
        ENTRY_OPEN.store(true, Ordering::Release);
        let owner = Owner::open(&fixture.home, conditional_entry).unwrap();
        save(&owner, Store::Credentials, &json!({"old":"dummy"})).unwrap();
        let before = fs::read(owner.path(Store::Credentials)).unwrap();
        ENTRY_OPEN.store(false, Ordering::Release);
        assert!(save(&owner, Store::Credentials, &json!({"new":"dummy"})).is_err());
        assert_eq!(fs::read(owner.path(Store::Credentials)).unwrap(), before);
        assert!(!owner.root_path.join("auth.json.tmp").exists());
        ENTRY_OPEN.store(true, Ordering::Release);
        assert!(owner.load::<Value>(Store::Credentials, "bounded").is_err());
    }

    #[test]
    fn windows_m2_store_retains_full_old_identities_after_rotation_and_deletion() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        save(&owner, Store::Credentials, &json!({"dummy":1})).unwrap();
        let first = owner.version().unwrap().unwrap();
        save(&owner, Store::Credentials, &json!({"dummy":2})).unwrap();
        let next = owner.version().unwrap().unwrap();
        assert_ne!(first.identity, next.identity);
        owner.delete(Some(&next)).unwrap();
        let state = owner.state.lock().unwrap();
        assert!(state.identities.contains(&first.identity));
        assert!(state.identities.contains(&next.identity));
        assert_eq!(
            serde_json::to_value(&first).unwrap()["identity"]["file_id"]
                .as_array()
                .unwrap()
                .len(),
            16
        );
    }

    #[test]
    fn windows_m2_store_exact_deletion_refuses_an_open_writer() {
        let fixture = Fixture::new();
        let owner = fixture.owner();
        save(&owner, Store::Credentials, &json!({"dummy":1})).unwrap();
        let version = owner.version().unwrap().unwrap();
        let writer = owner
            .root
            .open_file(OsStr::new("auth.json"), true, false)
            .unwrap();
        assert!(owner.delete(Some(&version)).is_err());
        assert_eq!(load(&owner, Store::Credentials), Some(json!({"dummy":1})));
        drop(writer);
        assert!(owner.delete(Some(&version)).unwrap());
    }
}
