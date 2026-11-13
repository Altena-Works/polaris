//! Private Windows account infrastructure. Registry envelopes remain schema 1;
//! the metadata-only protection journal has a distinct full-file-ID format.
use crate::{
    AuthError,
    protection::{WindowsFamilyDirectory, WindowsFamilyFile, WindowsFileIdentity},
    windows_store,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    io::{Read, Write},
    path::{Path, PathBuf},
};

const OWNER_LOCK: &str = "owner.lock";
const JOURNAL: &str = "protected-inodes.json";
const JOURNAL_TMP: &str = "protected-inodes.json.tmp";
const REGISTRY: &str = "registry.json";
const REGISTRY_TMP: &str = "registry.json.tmp";
const MAX_IDENTITIES: usize = 65_536;
// Bounded space for 65,536 complete 128-bit IDs and volume serials.
const MAX_JOURNAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
const SLOT_COUNT: usize = 16;
type Version = (WindowsFileIdentity, u64, i64, i64);

struct ReadFile {
    body: Vec<u8>,
    _file: WindowsFamilyFile,
    version: Version,
}

fn missing(error: &AuthError) -> bool {
    matches!(error, AuthError::Io(error) if error.kind() == std::io::ErrorKind::NotFound)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    platform: String,
    previous_revision: u64,
    revision: u64,
    identities: Vec<WindowsFileIdentity>,
}
impl Journal {
    fn initial() -> Self {
        Self {
            version: 2,
            platform: "windows_file_id_128".into(),
            previous_revision: 0,
            revision: 1,
            identities: Vec::new(),
        }
    }
    fn validate(&self) -> Result<(), AuthError> {
        if self.version != 2
            || self.platform != "windows_file_id_128"
            || self.revision == 0
            || self.identities.len() > MAX_IDENTITIES
            || (self.previous_revision == 0 && (self.revision != 1 || !self.identities.is_empty()))
            || (self.previous_revision != 0
                && self.previous_revision.checked_add(1) != Some(self.revision))
        {
            return Err(AuthError::RecoveryRequired);
        }
        let mut previous = None;
        for id in &self.identities {
            if !id.is_valid() || previous >= Some(*id) {
                return Err(AuthError::RecoveryRequired);
            }
            previous = Some(*id);
        }
        Ok(())
    }
    fn contains(&self, id: WindowsFileIdentity) -> bool {
        self.identities.binary_search(&id).is_ok()
    }
    fn insert(&mut self, id: WindowsFileIdentity) -> Result<(), AuthError> {
        match self.identities.binary_search(&id) {
            Ok(_) => return Ok(()),
            Err(index) => {
                if self.identities.len() == MAX_IDENTITIES {
                    return Err(AuthError::Protection);
                }
                self.identities.insert(index, id);
            }
        }
        self.previous_revision = self.revision;
        self.revision = self.revision.checked_add(1).ok_or(AuthError::Protection)?;
        Ok(())
    }
    fn ids(&self) -> BTreeSet<WindowsFileIdentity> {
        self.identities.iter().copied().collect()
    }
}

pub struct AccountDirectory {
    directory: WindowsFamilyDirectory,
    home_path: PathBuf,
}

pub(crate) struct SlotLease(WindowsFamilyFile);
impl Drop for SlotLease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
pub struct OwnerLock(WindowsFamilyFile);
impl Drop for OwnerLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
impl OwnerLock {
    fn verify(&self, directory: &AccountDirectory) -> Result<(), AuthError> {
        directory.check()?;
        let current = directory
            .directory
            .open_file(OsStr::new(OWNER_LOCK), true, false)?;
        if current.identity()? != self.0.identity()? {
            return Err(AuthError::Protection);
        }
        Ok(())
    }
}

impl AccountDirectory {
    pub fn open() -> Result<Self, AuthError> {
        let home = windows_store::trusted_home()?;
        Self::open_trusted(&home)
    }
    fn open_trusted(home: &Path) -> Result<Self, AuthError> {
        let root = windows_store::root(home)?;
        let directory = match root.child(OsStr::new("accounts"), false) {
            Ok(directory) => directory,
            Err(error) if missing(&error) => match root.child(OsStr::new("accounts"), true) {
                Ok(directory) => directory,
                Err(AuthError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    root.child(OsStr::new("accounts"), false)?
                }
                Err(error) => return Err(error),
            },
            Err(error) => return Err(error),
        };
        root.sync_all()?;
        let result = Self {
            directory,
            home_path: home.to_owned(),
        };
        result.census()?;
        let owner = result.owner_lock(true)?;
        let genesis = !result.present(JOURNAL)?
            && !result.present(JOURNAL_TMP)?
            && !result.present(REGISTRY)?
            && !result.present(REGISTRY_TMP)?;
        for slot in 0..SLOT_COUNT {
            let file = result.fixed_lock(&format!("refresh-{slot:02}.lock"), genesis)?;
            file.sync_all()?;
        }
        result.directory.sync_all()?;
        result.ensure_journal()?;
        owner.verify(&result)?;
        Ok(result)
    }
    #[cfg(test)]
    pub(crate) fn open_for_test(home: &Path) -> Result<Self, AuthError> {
        Self::open_trusted(home)
    }

    fn open_reader(home: &Path) -> Result<Option<Self>, AuthError> {
        let root = windows_store::root(home)?;
        let directory = match root.child(OsStr::new("accounts"), false) {
            Ok(directory) => directory,
            Err(error) if missing(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let result = Self {
            directory,
            home_path: home.to_owned(),
        };
        result.census()?;
        Ok(Some(result))
    }
    fn check(&self) -> Result<(), AuthError> {
        windows_store::verify_current()?;
        let current = windows_store::root(&self.home_path)?.child(OsStr::new("accounts"), false)?;
        self.directory.revalidate()?;
        if current.identity() != self.directory.identity() {
            return Err(AuthError::Protection);
        }
        Ok(())
    }
    fn census(&self) -> Result<(), AuthError> {
        self.check()?;
        let mut seen = BTreeSet::new();
        for entry in self.directory.entries(32)? {
            let name = entry
                .name
                .to_str()
                .ok_or(AuthError::Protection)?
                .to_ascii_lowercase();
            let slot = (0..SLOT_COUNT).any(|slot| name == format!("refresh-{slot:02}.lock"));
            if entry.child.is_some()
                || !seen.insert(name.clone())
                || (!slot
                    && ![OWNER_LOCK, JOURNAL, JOURNAL_TMP, REGISTRY, REGISTRY_TMP]
                        .contains(&name.as_str()))
            {
                return Err(AuthError::Protection);
            }
        }
        Ok(())
    }
    fn fixed_lock(&self, name: &str, create: bool) -> Result<WindowsFamilyFile, AuthError> {
        match self.directory.open_file(OsStr::new(name), true, false) {
            Ok(file) => Ok(file),
            Err(error) if create && missing(&error) => {
                match self.directory.open_file(OsStr::new(name), true, true) {
                    Ok(file) => Ok(file),
                    Err(AuthError::Io(error))
                        if error.kind() == std::io::ErrorKind::AlreadyExists =>
                    {
                        self.directory.open_file(OsStr::new(name), true, false)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }
    fn owner_lock(&self, genesis: bool) -> Result<OwnerLock, AuthError> {
        if !self.present(OWNER_LOCK)? {
            if !genesis {
                return Err(AuthError::RecoveryRequired);
            }
            for name in [JOURNAL, JOURNAL_TMP, REGISTRY, REGISTRY_TMP] {
                if self.present(name)? {
                    return Err(AuthError::RecoveryRequired);
                }
            }
            for slot in 0..SLOT_COUNT {
                if self.present(&format!("refresh-{slot:02}.lock"))? {
                    return Err(AuthError::RecoveryRequired);
                }
            }
        }
        let file = self.fixed_lock(OWNER_LOCK, genesis)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(AuthError::Busy),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        let owner = OwnerLock(file);
        owner.verify(self)?;
        Ok(owner)
    }
    fn optional(&self, name: &str) -> Result<Option<WindowsFamilyFile>, AuthError> {
        match self.directory.open_mutable_file(OsStr::new(name)) {
            Ok(file) => Ok(Some(file)),
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }
    fn present(&self, name: &str) -> Result<bool, AuthError> {
        self.optional(name).map(|file| file.is_some())
    }
    fn read(&self, name: &str, limit: u64) -> Result<Option<ReadFile>, AuthError> {
        self.optional(name)?
            .map(|file| Self::read_file(file, limit))
            .transpose()
    }
    fn read_file(mut file: WindowsFamilyFile, limit: u64) -> Result<ReadFile, AuthError> {
        let before = file.version()?;
        if before.1 > limit {
            return Err(AuthError::RecoveryRequired);
        }
        let mut body = Vec::new();
        (&mut file).take(limit + 1).read_to_end(&mut body)?;
        if body.len() as u64 > limit || file.version()? != before {
            return Err(AuthError::RecoveryRequired);
        }
        Ok(ReadFile {
            body,
            _file: file,
            version: before,
        })
    }
    fn read_journal(&self, name: &str) -> Result<(Journal, ReadFile), AuthError> {
        let file = self
            .read(name, MAX_JOURNAL_BYTES)?
            .ok_or(AuthError::RecoveryRequired)?;
        let journal: Journal =
            serde_json::from_slice(&file.body).map_err(|_| AuthError::RecoveryRequired)?;
        journal.validate()?;
        if journal
            .identities
            .iter()
            .any(|id| !id.same_volume(self.directory.identity()))
        {
            return Err(AuthError::RecoveryRequired);
        }
        Ok((journal, file))
    }
    fn publish(&self, source: &str, target: &str, expected: &ReadFile) -> Result<(), AuthError> {
        self.check()?;
        self.directory.replace_exact_version(
            OsStr::new(source),
            OsStr::new(target),
            expected.version,
        )?;
        self.directory.sync_all()?;
        self.check()
    }
    fn publish_journal(&self, journal: &Journal) -> Result<(), AuthError> {
        journal.validate()?;
        let body = serde_json::to_vec(journal).map_err(|_| AuthError::RecoveryRequired)?;
        if body.len() as u64 > MAX_JOURNAL_BYTES || self.present(JOURNAL_TMP)? {
            return Err(AuthError::RecoveryRequired);
        }
        let mut file = self
            .directory
            .open_file(OsStr::new(JOURNAL_TMP), true, true)?;
        file.write_all(&body)?;
        file.sync_all()?;
        drop(file);
        let (observed, snapshot) = self.read_journal(JOURNAL_TMP)?;
        if observed != *journal {
            return Err(AuthError::RecoveryRequired);
        }
        #[cfg(test)]
        fault("journal_tmp_synced")?;
        self.publish(JOURNAL_TMP, JOURNAL, &snapshot)
    }
    fn ensure_journal(&self) -> Result<Journal, AuthError> {
        let canonical = self.present(JOURNAL)?;
        let temporary = self.present(JOURNAL_TMP)?;
        match (canonical, temporary) {
            (false, false) => {
                if self.present(REGISTRY)? || self.present(REGISTRY_TMP)? {
                    return Err(AuthError::RecoveryRequired);
                }
                let journal = Journal::initial();
                self.publish_journal(&journal)?;
                Ok(journal)
            }
            (true, false) => self.read_journal(JOURNAL).map(|(journal, _)| journal),
            (false, true) => {
                let (journal, file) = self.read_journal(JOURNAL_TMP)?;
                if journal != Journal::initial()
                    || self.present(REGISTRY)?
                    || self.present(REGISTRY_TMP)?
                {
                    return Err(AuthError::RecoveryRequired);
                }
                self.publish(JOURNAL_TMP, JOURNAL, &file)?;
                Ok(journal)
            }
            (true, true) => {
                let (canonical, _held) = self.read_journal(JOURNAL)?;
                let (temporary, file) = self.read_journal(JOURNAL_TMP)?;
                if canonical.revision.checked_add(1) != Some(temporary.revision)
                    || !canonical
                        .identities
                        .iter()
                        .all(|id| temporary.contains(*id))
                {
                    return Err(AuthError::RecoveryRequired);
                }
                self.publish(JOURNAL_TMP, JOURNAL, &file)?;
                Ok(temporary)
            }
        }
    }
    fn read_journaled(&self, name: &str, journal: &Journal) -> Result<Option<ReadFile>, AuthError> {
        let Some(file) = self.optional(name)? else {
            return Ok(None);
        };
        if !journal.contains(file.identity()?) {
            return Err(AuthError::RecoveryRequired);
        }
        // Membership is checked on this handle before reading any registry byte.
        Self::read_file(file, MAX_REGISTRY_BYTES).map(Some)
    }
    pub(crate) fn registry_writer(&self) -> Result<RegistryWriter<'_>, AuthError> {
        self.census()?;
        let owner = self.owner_lock(false)?;
        let journal = self.ensure_journal()?;
        windows_store::merge_native_identities(&journal.ids())?;
        let canonical = self
            .read_journaled(REGISTRY, &journal)?
            .map(|file| file.body);
        let temporary = self.read_journaled(REGISTRY_TMP, &journal)?;
        owner.verify(self)?;
        Ok(RegistryWriter {
            directory: self,
            _owner: owner,
            journal,
            canonical,
            temporary,
        })
    }
    pub(crate) fn try_slot_lease(&self, index: usize) -> Result<Option<SlotLease>, AuthError> {
        if index >= SLOT_COUNT {
            return Err(AuthError::AccountLimit);
        }
        self.check()?;
        let file = self.fixed_lock(&format!("refresh-{index:02}.lock"), false)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(SlotLease(file))),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
    pub fn path(&self) -> PathBuf {
        self.home_path.join(".polaris").join("accounts")
    }
}

pub(crate) struct RegistryWriter<'a> {
    directory: &'a AccountDirectory,
    _owner: OwnerLock,
    journal: Journal,
    canonical: Option<Vec<u8>>,
    temporary: Option<ReadFile>,
}
impl RegistryWriter<'_> {
    pub(crate) fn canonical(&self) -> Option<&[u8]> {
        self.canonical.as_deref()
    }
    pub(crate) fn temporary(&self) -> Option<&[u8]> {
        self.temporary.as_ref().map(|file| file.body.as_slice())
    }
    pub(crate) fn protection_revision(&self) -> u64 {
        self.journal.revision
    }
    pub(crate) fn publish_temporary(&mut self) -> Result<(), AuthError> {
        let file = self.temporary.take().ok_or(AuthError::RecoveryRequired)?;
        self._owner.verify(self.directory)?;
        self.directory.publish(REGISTRY_TMP, REGISTRY, &file)?;
        self.canonical = Some(file.body);
        Ok(())
    }
    pub(crate) fn replace(
        &mut self,
        build: impl FnOnce(u64) -> Result<Vec<u8>, AuthError>,
    ) -> Result<(), AuthError> {
        if self.temporary.is_some() || self.journal.identities.len() == MAX_IDENTITIES {
            return Err(AuthError::RecoveryRequired);
        }
        self._owner.verify(self.directory)?;
        let mut file = self
            .directory
            .directory
            .open_file(OsStr::new(REGISTRY_TMP), true, true)?;
        self.journal.insert(file.identity()?)?;
        self.directory.publish_journal(&self.journal)?;
        windows_store::merge_native_identities(&self.journal.ids())?;
        #[cfg(test)]
        fault("registry_tmp_created")?;
        let body = build(self.journal.revision)?;
        if body.len() as u64 > MAX_REGISTRY_BYTES {
            return Err(AuthError::Protection);
        }
        #[cfg(test)]
        if REGISTRY_FAULT.with(|f| f.get()) == Some("registry_tmp_partial") {
            file.write_all(&body[..body.len() / 2])?;
            file.sync_all()?;
            return Err(AuthError::RecoveryRequired);
        }
        file.write_all(&body)?;
        file.sync_all()?;
        drop(file);
        #[cfg(test)]
        fault("registry_tmp_synced")?;
        let snapshot = self
            .directory
            .read_journaled(REGISTRY_TMP, &self.journal)?
            .ok_or(AuthError::RecoveryRequired)?;
        if snapshot.body != body {
            return Err(AuthError::RecoveryRequired);
        }
        self._owner.verify(self.directory)?;
        self.directory.publish(REGISTRY_TMP, REGISTRY, &snapshot)?;
        self.canonical = Some(body);
        Ok(())
    }
}

/// Never creates or recovers; incomplete infrastructure and any tmp refuse.
pub(crate) fn read_registry_read_only(home: &Path) -> Result<Option<Vec<u8>>, AuthError> {
    let Some(directory) = AccountDirectory::open_reader(home)? else {
        return Ok(None);
    };
    if !directory.present(OWNER_LOCK)?
        || !directory.present(JOURNAL)?
        || directory.present(JOURNAL_TMP)?
        || directory.present(REGISTRY_TMP)?
    {
        return Err(AuthError::RecoveryRequired);
    }
    let owner = directory.owner_lock(false)?;
    for slot in 0..SLOT_COUNT {
        directory.fixed_lock(&format!("refresh-{slot:02}.lock"), false)?;
    }
    let (journal, _file) = directory.read_journal(JOURNAL)?;
    let body = directory
        .read_journaled(REGISTRY, &journal)?
        .map(|file| file.body);
    windows_store::merge_native_identities(&journal.ids())?;
    owner.verify(&directory)?;
    Ok(body)
}

pub(crate) fn with_reader_protection<R>(
    home: &Path,
    callback: impl FnOnce(&crate::protection::ProtectedPathsSnapshot) -> R,
) -> Result<R, AuthError> {
    let Some(directory) = AccountDirectory::open_reader(home)? else {
        let value = windows_store::with_snapshot(&BTreeSet::new(), callback)?;
        if AccountDirectory::open_reader(home)?.is_some() {
            return Err(AuthError::RecoveryRequired);
        }
        return Ok(value);
    };
    if !directory.present(OWNER_LOCK)?
        || !directory.present(JOURNAL)?
        || directory.present(JOURNAL_TMP)?
        || directory.present(REGISTRY_TMP)?
    {
        return Err(AuthError::RecoveryRequired);
    }
    let owner = directory.owner_lock(false)?;
    let (journal, _file) = directory.read_journal(JOURNAL)?;
    for slot in 0..SLOT_COUNT {
        directory.fixed_lock(&format!("refresh-{slot:02}.lock"), false)?;
    }
    let value = windows_store::with_snapshot(&journal.ids(), callback)?;
    owner.verify(&directory)?;
    Ok(value)
}

#[cfg(test)]
thread_local! { pub(crate) static REGISTRY_FAULT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) }; }
#[cfg(test)]
fn fault(point: &'static str) -> Result<(), AuthError> {
    if REGISTRY_FAULT.with(|f| f.get()) == Some(point) {
        return Err(AuthError::Io(std::io::Error::other(point)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Credentials,
        accounts::store::{AccountState, AccountStore},
    };
    use std::{fs, os::windows::process::CommandExt, process::Command};
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    fn credentials() -> Credentials {
        Credentials {
            access_token: "dummy-access".into(),
            refresh_token: "dummy-refresh".into(),
            account_id: "dummy-account".into(),
            expires_at: Some(100),
        }
    }
    fn register(store: &AccountStore) -> crate::accounts::store::Reservation {
        let reservation = store
            .begin_registration(Some("fixture account".into()))
            .unwrap();
        store.mark_exchange_pending(&reservation).unwrap();
        store
            .complete_registration(&reservation, credentials())
            .unwrap();
        reservation
    }
    fn scenario(mode: &str, phase: &str, home: &Path) {
        match mode {
            "genesis" => {
                let directory = AccountDirectory::open().unwrap();
                assert_eq!(directory.directory.entries(32).unwrap().len(), 18);
                assert!(!directory.path().join(REGISTRY).exists());
                let (journal, _) = directory.read_journal(JOURNAL).unwrap();
                assert_eq!(journal, Journal::initial());
                let store = AccountStore::open().unwrap();
                assert!(store.snapshot().unwrap().accounts.is_empty());
                assert_eq!(
                    AccountStore::read_only_snapshot()
                        .unwrap()
                        .registry_revision,
                    1
                );
            }
            "transitions" => {
                let store = AccountStore::open().unwrap();
                let reservation = register(&store);
                let view = store
                    .view(&reservation.registration_id, reservation.generation)
                    .unwrap();
                assert_eq!(view.credentials, Some(credentials()));
                store
                    .set_label(
                        &reservation.registration_id,
                        reservation.generation,
                        Some("renamed".into()),
                    )
                    .unwrap();
                let refresh = store
                    .begin_refresh(
                        &reservation.registration_id,
                        reservation.generation,
                        view.token_revision,
                    )
                    .unwrap();
                let mut next = credentials();
                next.access_token = "dummy-refreshed".into();
                store
                    .complete_refresh(
                        &reservation.registration_id,
                        reservation.generation,
                        &refresh,
                        view.token_revision,
                        next.clone(),
                    )
                    .unwrap();
                let view = store
                    .view(&reservation.registration_id, reservation.generation)
                    .unwrap();
                assert_eq!(view.credentials, Some(next));
                assert!(view.token_revision > 1);
                store
                    .logout(&reservation.registration_id, reservation.generation)
                    .unwrap();
                assert_eq!(
                    store.snapshot().unwrap().accounts[0].state,
                    AccountState::Disconnected
                );
                let reused = store.begin_registration(None).unwrap();
                assert_ne!(reused.registration_id, reservation.registration_id);
            }
            "restart" => {
                if phase == "write" {
                    register(&AccountStore::open().unwrap());
                }
                let snapshot = AccountStore::read_only_snapshot().unwrap();
                assert_eq!(snapshot.accounts.len(), 1);
                assert_eq!(snapshot.accounts[0].state, AccountState::Ready);
                let store = AccountStore::open().unwrap();
                let view = store
                    .view(
                        &snapshot.accounts[0].registration_id,
                        snapshot.accounts[0].generation,
                    )
                    .unwrap();
                assert_eq!(view.credentials, Some(credentials()));
            }
            "cancel" => {
                let store = AccountStore::open().unwrap();
                let before = store.begin_registration(None).unwrap();
                store.cancel_registration(&before, false).unwrap();
                assert_eq!(
                    store.snapshot().unwrap().accounts[0].state,
                    AccountState::Disconnected
                );
                let after = store.begin_registration(None).unwrap();
                store.mark_exchange_pending(&after).unwrap();
                store.cancel_registration(&after, true).unwrap();
                let current = store.snapshot().unwrap();
                assert_eq!(current.accounts[0].state, AccountState::Disconnected);
                let reopened = AccountStore::open().unwrap().snapshot().unwrap();
                assert_eq!(current, reopened);
                let ready = register(&store);
                let reauth = store
                    .begin_reauthentication(&ready.registration_id, ready.generation)
                    .unwrap();
                store.mark_exchange_pending(&reauth).unwrap();
                store.cancel_registration(&reauth, true).unwrap();
                assert_eq!(
                    store.snapshot().unwrap().accounts[0].state,
                    AccountState::ReauthRequired
                );
            }
            "slot_lock" => {
                let a = AccountDirectory::open().unwrap();
                let b = AccountDirectory::open().unwrap();
                let held = a.try_slot_lease(0).unwrap().unwrap();
                assert!(b.try_slot_lease(0).unwrap().is_none());
                assert!(b.try_slot_lease(1).unwrap().is_some());
                drop(held);
                assert!(b.try_slot_lease(0).unwrap().is_some());
                assert!(matches!(b.try_slot_lease(16), Err(AuthError::AccountLimit)));
                let owner = a.owner_lock(false).unwrap();
                assert!(matches!(b.registry_writer(), Err(AuthError::Busy)));
                drop(owner);
                assert!(b.registry_writer().is_ok());
            }
            "tmp_recovery" => {
                let store = AccountStore::open().unwrap();
                store.snapshot().unwrap();
                REGISTRY_FAULT.with(|f| f.set(Some("registry_tmp_synced")));
                assert!(store.begin_registration(Some("recovered".into())).is_err());
                REGISTRY_FAULT.with(|f| f.set(None));
                assert!(matches!(
                    AccountStore::read_only_snapshot(),
                    Err(AuthError::RecoveryRequired)
                ));
                let recovered = AccountStore::open().unwrap().snapshot().unwrap();
                assert_eq!(recovered.accounts.len(), 1);
                assert_eq!(recovered.accounts[0].label.as_deref(), Some("recovered"));
                assert_eq!(AccountStore::read_only_snapshot().unwrap(), recovered);
            }
            "partial_tmp" => {
                let store = AccountStore::open().unwrap();
                store.snapshot().unwrap();
                let canonical = fs::read(home.join(".polaris/accounts/registry.json")).unwrap();
                REGISTRY_FAULT.with(|f| f.set(Some("registry_tmp_partial")));
                assert!(store.begin_registration(None).is_err());
                REGISTRY_FAULT.with(|f| f.set(None));
                let temporary = fs::read(home.join(".polaris/accounts/registry.json.tmp")).unwrap();
                assert!(AccountStore::open().unwrap().snapshot().is_err());
                assert_eq!(
                    fs::read(home.join(".polaris/accounts/registry.json")).unwrap(),
                    canonical
                );
                assert_eq!(
                    fs::read(home.join(".polaris/accounts/registry.json.tmp")).unwrap(),
                    temporary
                );
            }
            "metadata_first" => {
                let dir = AccountDirectory::open().unwrap();
                let mut writer = dir.registry_writer().unwrap();
                REGISTRY_FAULT.with(|f| f.set(Some("registry_tmp_created")));
                let called = std::cell::Cell::new(false);
                assert!(
                    writer
                        .replace(|_| {
                            called.set(true);
                            Ok(b"dummy credential".to_vec())
                        })
                        .is_err()
                );
                REGISTRY_FAULT.with(|f| f.set(None));
                assert!(!called.get());
                assert!(fs::read(dir.path().join(REGISTRY_TMP)).unwrap().is_empty());
                let (journal, _) = dir.read_journal(JOURNAL).unwrap();
                let tmp = dir.optional(REGISTRY_TMP).unwrap().unwrap();
                assert!(journal.contains(tmp.identity().unwrap()));
                assert!(
                    !fs::read_to_string(dir.path().join(JOURNAL))
                        .unwrap()
                        .contains("credential")
                );
            }
            "journal_recovery" => {
                let dir = AccountDirectory::open().unwrap();
                let mut journal = dir.read_journal(JOURNAL).unwrap().0;
                journal
                    .insert(
                        dir.optional(OWNER_LOCK)
                            .unwrap()
                            .unwrap()
                            .identity()
                            .unwrap(),
                    )
                    .unwrap();
                REGISTRY_FAULT.with(|f| f.set(Some("journal_tmp_synced")));
                assert!(dir.publish_journal(&journal).is_err());
                REGISTRY_FAULT.with(|f| f.set(None));
                assert!(read_registry_read_only(home).is_err());
                assert_eq!(
                    AccountDirectory::open()
                        .unwrap()
                        .read_journal(JOURNAL)
                        .unwrap()
                        .0,
                    journal
                );
                assert!(!dir.path().join(JOURNAL_TMP).exists());
            }
            "journal_validation" => {
                let dir = AccountDirectory::open().unwrap();
                let id = dir
                    .optional(OWNER_LOCK)
                    .unwrap()
                    .unwrap()
                    .identity()
                    .unwrap();
                let mut journal = Journal::initial();
                journal.validate().unwrap();
                journal.insert(id).unwrap();
                journal.validate().unwrap();
                let original = journal.clone();
                journal.insert(id).unwrap();
                assert_eq!(journal, original);
                let mut encoded = serde_json::to_value(id).unwrap();
                encoded["file_id"][15] =
                    serde_json::json!(encoded["file_id"][15].as_u64().unwrap() ^ 1);
                let upper: WindowsFileIdentity = serde_json::from_value(encoded).unwrap();
                assert_ne!(upper, id);
                assert!(!journal.contains(upper));
                journal.identities.push(id);
                assert!(journal.validate().is_err());
                let mut old = serde_json::to_value(Journal::initial()).unwrap();
                old["version"] = 1.into();
                assert!(
                    serde_json::from_value::<Journal>(old)
                        .unwrap()
                        .validate()
                        .is_err()
                );
            }
            "incomplete_reader" => {
                let root = windows_store::root(home).unwrap();
                let dir = root.child(OsStr::new("accounts"), true).unwrap();
                assert!(matches!(
                    read_registry_read_only(home),
                    Err(AuthError::RecoveryRequired)
                ));
                assert!(dir.entries(32).unwrap().is_empty());
                let file = dir.open_file(OsStr::new(REGISTRY), true, true).unwrap();
                drop(file);
                assert!(matches!(
                    AccountDirectory::open(),
                    Err(AuthError::RecoveryRequired)
                ));
                assert!(
                    dir.entries(32)
                        .unwrap()
                        .iter()
                        .all(|entry| entry.name == REGISTRY)
                );
            }
            "foreign_entries" => {
                let dir = AccountDirectory::open().unwrap();
                let mut file = dir
                    .directory
                    .open_file(OsStr::new("foreign.bin"), true, true)
                    .unwrap();
                file.write_all(b"dummy foreign").unwrap();
                drop(file);
                let before = fs::read(dir.path().join(JOURNAL)).unwrap();
                assert!(AccountDirectory::open().is_err());
                assert_eq!(fs::read(dir.path().join(JOURNAL)).unwrap(), before);
                assert_eq!(
                    fs::read(dir.path().join("foreign.bin")).unwrap(),
                    b"dummy foreign"
                );
            }
            "unjournaled_registry" => {
                let dir = AccountDirectory::open().unwrap();
                let mut file = dir
                    .directory
                    .open_file(OsStr::new(REGISTRY), true, true)
                    .unwrap();
                file.write_all(b"dummy unjournaled").unwrap();
                drop(file);
                assert!(matches!(
                    dir.registry_writer(),
                    Err(AuthError::RecoveryRequired)
                ));
                assert!(matches!(
                    read_registry_read_only(home),
                    Err(AuthError::RecoveryRequired)
                ));
                assert_eq!(
                    fs::read(dir.path().join(REGISTRY)).unwrap(),
                    b"dummy unjournaled"
                );
            }
            "protection_snapshot" => {
                let store = AccountStore::open().unwrap();
                register(&store);
                let api = crate::api_key::default_path().unwrap();
                crate::api_key::save_to(&api, "dummy-first").unwrap();
                let before = crate::protection::with_protected_paths(Clone::clone).unwrap();
                assert!(
                    before
                        .windows_contains_path(&home.join(".polaris").join("AUTH.JSON"))
                        .unwrap()
                );
                assert!(
                    before
                        .windows_contains_path(
                            &home.join(".polaris").join("accounts").join("nested")
                        )
                        .unwrap()
                );
                assert!(
                    !before
                        .windows_contains_path(&home.join("ordinary.txt"))
                        .unwrap()
                );
                assert!(before.identities().is_empty());
                assert!(!before.windows_identities().is_empty());
                crate::api_key::save_to(&api, "dummy-rotated").unwrap();
                let after = crate::protection::with_protected_paths(Clone::clone).unwrap();
                assert!(
                    before
                        .windows_identities()
                        .is_subset(after.windows_identities())
                );
                assert!(after.windows_identities().len() > before.windows_identities().len());
                let dir = AccountDirectory::open().unwrap();
                let journal = dir.read_journal(JOURNAL).unwrap().0;
                assert!(journal.ids().is_subset(after.windows_identities()));
            }
            "host_protection" => {
                let source = home.join("host-source.bin");
                fs::write(&source, b"dummy-source").unwrap();
                crate::protection::protect_path(&source).unwrap();
                let file = fs::File::open(&source).unwrap();
                let id = WindowsFileIdentity::from_file(&file).unwrap();
                let snapshot = crate::protection::with_protected_paths(Clone::clone).unwrap();
                assert!(snapshot.windows_identities().contains(&id));
                assert!(snapshot.windows_contains_path(&source).unwrap());
                let dest = home.join("host-owned.json");
                {
                    let mut guard = crate::protection::protect_store(&dest).unwrap();
                    let file = fs::File::create(&dest).unwrap();
                    guard.remember_file(&file).unwrap();
                }
                let snapshot = crate::protection::with_protected_paths(Clone::clone).unwrap();
                assert!(snapshot.windows_contains_path(&dest).unwrap());
                assert!(
                    snapshot
                        .windows_contains_path(&dest.with_extension("json.tmp"))
                        .unwrap()
                );
                crate::protection::use_trusted_home(home).unwrap();
                assert!(crate::protection::use_trusted_home(&home.join("another")).is_err());
                assert_eq!(fs::read(&source).unwrap(), b"dummy-source");
            }
            "protection_incomplete" => {
                let dir = AccountDirectory::open().unwrap();
                let mut file = dir
                    .directory
                    .open_file(OsStr::new(JOURNAL_TMP), true, true)
                    .unwrap();
                file.write_all(b"dummy corrupt metadata").unwrap();
                drop(file);
                let called = std::cell::Cell::new(false);
                assert!(crate::protection::with_protected_paths(|_| called.set(true)).is_err());
                assert!(!called.get());
                assert_eq!(
                    fs::read(dir.path().join(JOURNAL_TMP)).unwrap(),
                    b"dummy corrupt metadata"
                );
            }
            "protection_late_directory" => {
                let value = crate::protection::with_protected_paths(|_| {
                    fs::create_dir(home.join(".polaris").join("accounts")).unwrap();
                    "discard this snapshot"
                });
                assert!(value.is_err());
                assert!(home.join(".polaris").join("accounts").is_dir());
            }
            "protection_reserved_mcp" => {
                let mcp = windows_store::root(home)
                    .unwrap()
                    .child(OsStr::new("mcp"), true)
                    .unwrap();
                let mut ids = BTreeSet::new();
                for name in ["servers.json", "secrets.json", "catalog.json", "owner.lock"] {
                    let mut file = mcp.open_file(OsStr::new(name), true, true).unwrap();
                    file.write_all(b"dummy reserved artifact").unwrap();
                    ids.insert(file.identity().unwrap());
                }
                let snapshot = crate::protection::with_protected_paths(Clone::clone).unwrap();
                for name in ["servers.json", "secrets.json", "catalog.json", "owner.lock"] {
                    let path = home.join(".polaris").join("mcp").join(name);
                    assert!(snapshot.windows_contains_path(&path).unwrap());
                    let mut temporary = path.into_os_string();
                    temporary.push(".tmp");
                    assert!(
                        snapshot
                            .windows_contains_path(Path::new(&temporary))
                            .unwrap()
                    );
                }
                assert!(ids.is_subset(snapshot.windows_identities()));
            }
            _ => panic!("unknown fixture case"),
        }
    }
    fn run_case(name: &str, mode: &str) {
        const CHILD: &str = "POLARIS_M2_ACCOUNTS_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let home = PathBuf::from(std::env::var_os("POLARIS_M2_ACCOUNTS_HOME").unwrap());
            let allowed = PathBuf::from(std::env::var_os("POLARIS_WINDOWS_TEST_ROOT").unwrap())
                .canonicalize()
                .unwrap();
            assert!(home.canonicalize().unwrap().starts_with(allowed));
            windows_store::install_test_home(&home).unwrap();
            scenario(
                mode,
                &std::env::var("POLARIS_M2_ACCOUNTS_PHASE").unwrap(),
                &home,
            );
            return;
        }
        let mut builder = tempfile::Builder::new();
        builder.prefix("m2-accounts-");
        let dir = match std::env::var_os("POLARIS_WINDOWS_TEST_ROOT") {
            Some(root) => builder.tempdir_in(root),
            None => builder.tempdir(),
        }
        .unwrap();
        let home = dir.path().join("個人 home");
        fs::create_dir(&home).unwrap();
        let phases = if mode == "restart" {
            vec!["write", "read"]
        } else {
            vec!["once"]
        };
        for phase in phases {
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    &format!("accounts::directory::tests::{name}"),
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .env("POLARIS_M2_ACCOUNTS_HOME", &home)
                .env("POLARIS_M2_ACCOUNTS_PHASE", phase)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success()
                    && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
                "fixture case {mode}/{phase}: {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
    macro_rules! native_case {
        ($name:ident,$mode:literal) => {
            #[test]
            fn $name() {
                run_case(stringify!($name), $mode)
            }
        };
    }
    native_case!(
        windows_m2_accounts_genesis_fixed_private_infrastructure,
        "genesis"
    );
    native_case!(
        windows_m2_accounts_register_refresh_label_logout_reuse,
        "transitions"
    );
    native_case!(
        windows_m2_accounts_public_snapshot_and_credentials_restart,
        "restart"
    );
    native_case!(
        windows_m2_accounts_cancel_before_and_after_exchange,
        "cancel"
    );
    native_case!(
        windows_m2_accounts_slot_and_owner_locks_release,
        "slot_lock"
    );
    native_case!(
        windows_m2_accounts_complete_tmp_operation_recovers_exactly,
        "tmp_recovery"
    );
    native_case!(
        windows_m2_accounts_partial_tmp_preserves_canonical_and_tmp,
        "partial_tmp"
    );
    native_case!(
        windows_m2_accounts_identity_is_durable_before_builder,
        "metadata_first"
    );
    native_case!(
        windows_m2_accounts_journal_crash_recovery_is_monotonic,
        "journal_recovery"
    );
    native_case!(
        windows_m2_accounts_native_journal_full_width_and_revision,
        "journal_validation"
    );
    native_case!(
        windows_m2_accounts_read_only_never_repairs_incomplete_state,
        "incomplete_reader"
    );
    native_case!(
        windows_m2_accounts_foreign_entries_are_preserved,
        "foreign_entries"
    );
    native_case!(
        windows_m2_accounts_unjournaled_registry_is_not_read,
        "unjournaled_registry"
    );
    native_case!(
        windows_m2_accounts_protection_snapshot_full_ids_names_and_rotation,
        "protection_snapshot"
    );
    native_case!(
        windows_m2_accounts_host_source_and_store_guard,
        "host_protection"
    );
    native_case!(
        windows_m2_accounts_protection_incomplete_state_never_invokes_callback,
        "protection_incomplete"
    );
    native_case!(
        windows_m2_accounts_late_directory_discards_snapshot,
        "protection_late_directory"
    );
    native_case!(
        windows_m2_accounts_mcp_reserved_names_and_native_ids,
        "protection_reserved_mcp"
    );

    #[test]
    fn windows_auth_unavailable_accounts_directory_preserves_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".polaris/accounts");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(REGISTRY), b"dummy existing").unwrap();
        assert!(matches!(
            AccountDirectory::open(),
            Err(AuthError::Protection)
        ));
        assert!(matches!(
            AccountDirectory::open_for_test(dir.path()),
            Err(AuthError::Protection)
        ));
        assert!(matches!(
            read_registry_read_only(dir.path()),
            Err(AuthError::Protection)
        ));
        assert_eq!(fs::read(path.join(REGISTRY)).unwrap(), b"dummy existing");
        assert!(!path.join(OWNER_LOCK).exists());
    }
}
