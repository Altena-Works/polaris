//! Durable exact DACL deltas and job references. Ordinary Windows execution
//! remains gated until the helper and native acceptance work is complete.
mod acl;
mod runtime;
use super::{
    preflight,
    profiles::{BoundProfile, ProfileBinding, ProfileMode, Storage, Version},
};
use crate::SandboxError;
use polaris_auth::protection::{
    WindowsDirectorySecurity, WindowsFileIdentity, WindowsPinnedDirectory,
};
pub use runtime::ExecutionPermit;
pub(super) use runtime::{JobSecurity, RuntimeLease};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
};

const FILE: &str = "windows-grants.json";
const LOCK: &str = "windows-grants.lock";
const MAX_GRANTS: usize = 4096;
fn invalid(message: &str) -> io::Error {
    io::Error::other(message.to_owned())
}
fn enforced(error: io::Error) -> SandboxError {
    SandboxError::NotEnforced(error.to_string())
}
fn protection(error: polaris_auth::AuthError) -> io::Error {
    io::Error::other(error.to_string())
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn key(id: WindowsFileIdentity) -> io::Result<String> {
    Ok(hex(&Sha256::digest(serde_json::to_vec(&id)?)))
}
fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub(super) fn operation_id() -> io::Result<String> {
    let mut guid = windows_sys::core::GUID::from_u128(0);
    let result = unsafe { windows_sys::Win32::System::Com::CoCreateGuid(&mut guid) };
    if result < 0 {
        return Err(invalid("Grant operation ID creation failed"));
    }
    Ok(format!(
        "{:08x}{:04x}{:04x}{}",
        guid.data1,
        guid.data2,
        guid.data3,
        hex(&guid.data4)
    ))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GrantState {
    Prepared,
    Applied,
    Revoking,
    Revoked,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Right {
    ReadExecute,
    Modify,
}
impl Right {
    fn mask(self) -> u32 {
        match self {
            Self::ReadExecute => acl::READ_EXECUTE,
            Self::Modify => acl::MODIFY,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Root {
    path: PathBuf,
    identity: WindowsFileIdentity,
    baseline: acl::Descriptor,
    /// A recorded write set SE_DACL_AUTO_INHERITED on a baseline without it.
    /// Absent (false) records serialize exactly as before; a set record is
    /// refused by older binaries through `deny_unknown_fields`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    auto_inherited: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    sequence: u64,
    root: String,
    profile: ProfileBinding,
    sid: Vec<u8>,
    right: Right,
    state: GrantState,
    before_digest: [u8; 32],
    original_before: acl::Descriptor,
    delta: Option<Vec<u8>>,
    transition_before: acl::Descriptor,
    after_digest: [u8; 32],
}
impl Entry {
    fn transition_after(&self) -> io::Result<acl::Descriptor> {
        let mut after = self.transition_before.clone();
        if let Some(delta) = &self.delta {
            match self.state {
                GrantState::Prepared | GrantState::Applied => after = after.add(delta)?,
                GrantState::Revoking | GrantState::Revoked => {
                    let positions: Vec<_> = after
                        .aces
                        .iter()
                        .enumerate()
                        .filter(|(_, ace)| *ace == delta)
                        .map(|(i, _)| i)
                        .collect();
                    if positions.len() != 1 {
                        return Err(invalid("Grant delta cannot be uniquely removed"));
                    }
                    after.aces.remove(positions[0]);
                    after.validate()?;
                }
            }
        }
        Ok(after)
    }
    /// Classify the observed root for an unresolved transition and return the
    /// descriptor to (re)write. Besides the two recorded sides, a delta-bearing
    /// transition recorded before its root latched SE_DACL_AUTO_INHERITED may
    /// observe either side with only that bit newly set; the target keeps it.
    fn recovery_target(
        &self,
        current: &acl::Descriptor,
        root_latched: bool,
    ) -> io::Result<acl::Descriptor> {
        let before = &self.transition_before;
        let after = self.transition_after()?;
        if current == before || *current == after {
            return Ok(after);
        }
        let latchable =
            self.delta.is_some() && !root_latched && before.control & acl::AUTO_INHERITED == 0;
        if latchable && (*current == before.latched() || *current == after.latched()) {
            return Ok(after.latched());
        }
        Err(invalid("Unknown descriptor drift during grant recovery"))
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    schema_version: u32,
    roots: BTreeMap<String, Root>,
    grants: BTreeMap<String, Entry>,
    #[serde(default)]
    leases: BTreeMap<String, runtime::LeaseRecord>,
}
impl Journal {
    fn empty() -> Self {
        Self {
            schema_version: 1,
            roots: BTreeMap::new(),
            grants: BTreeMap::new(),
            leases: BTreeMap::new(),
        }
    }
    fn validate(&self) -> io::Result<()> {
        runtime::validate_leases(&self.leases, &self.grants)?;
        if self.schema_version != 1
            || self.grants.len() > MAX_GRANTS
            || self.roots.len() > MAX_GRANTS
        {
            return Err(invalid("Unsupported grant journal schema or capacity"));
        }
        for (name, root) in &self.roots {
            if !root.identity.is_valid() || key(root.identity)? != *name || !root.path.is_absolute()
            {
                return Err(invalid("Grant root identity is invalid"));
            }
            root.baseline.validate()?;
            if !self.grants.values().any(|entry| entry.root == *name) {
                return Err(invalid("Orphan grant root record"));
            }
            if root.auto_inherited
                && (root.baseline.control & acl::AUTO_INHERITED != 0
                    || !self
                        .grants
                        .values()
                        .any(|entry| entry.root == *name && entry.delta.is_some()))
            {
                return Err(invalid("Grant root inheritance latch is inconsistent"));
            }
        }
        let mut pending = BTreeMap::new();
        let mut active = std::collections::BTreeSet::new();
        let mut sequences = std::collections::BTreeSet::new();
        for (id, entry) in &self.grants {
            if !valid_id(id)
                || id != &entry.id
                || !self.roots.contains_key(&entry.root)
                || !entry.profile.root_identity.is_valid()
                || !entry.profile.folder_identity.is_valid()
                || !entry.profile.sid.starts_with("S-1-15-2-")
                || entry.profile.name.len() > 64
                || entry.sequence == 0
                || !sequences.insert(entry.sequence)
                || acl::sid_text(&entry.sid)? != entry.profile.sid
                || entry.delta.as_ref().is_some_and(|delta| {
                    !acl::allow(&entry.sid, entry.right.mask())
                        .is_ok_and(|expected| expected == *delta)
                })
                || !acl::valid_sid(&entry.sid)
            {
                return Err(invalid("Invalid grant profile or exact delta binding"));
            }
            entry.transition_before.validate()?;
            let baseline = &self.roots[&entry.root].baseline;
            if entry.delta.is_none()
                && !baseline
                    .aces
                    .contains(&acl::allow(&entry.sid, entry.right.mask())?)
            {
                return Err(invalid("Unowned existing ACE is absent from the baseline"));
            }
            if entry.state != GrantState::Revoked
                && !active.insert((
                    entry.root.clone(),
                    entry.profile.sid.clone(),
                    entry.right.mask(),
                ))
            {
                return Err(invalid(
                    "Duplicate active grant for the same SID and root rights",
                ));
            }
            if entry.transition_after()?.digest()? != entry.after_digest {
                return Err(invalid("Grant transition digest differs"));
            }
            if entry.original_before.digest()? != entry.before_digest
                || (matches!(entry.state, GrantState::Prepared | GrantState::Applied)
                    && entry.transition_before.digest()? != entry.before_digest)
            {
                return Err(invalid("Grant before descriptor digest differs"));
            }
            if matches!(entry.state, GrantState::Prepared | GrantState::Revoking)
                && pending.insert(&entry.root, id).is_some()
            {
                return Err(invalid("Multiple unresolved mutations for the same root"));
            }
        }
        Ok(())
    }
    fn expected(&self, root: &str, exclude: Option<&str>) -> io::Result<acl::Descriptor> {
        let record = self
            .roots
            .get(root)
            .ok_or_else(|| invalid("Missing grant root"))?;
        let mut descriptor = record.baseline.clone();
        if record.auto_inherited {
            descriptor.control |= acl::AUTO_INHERITED;
        }
        let mut entries: Vec<_> = self
            .grants
            .values()
            .filter(|entry| {
                entry.root == root
                    && Some(entry.id.as_str()) != exclude
                    && matches!(entry.state, GrantState::Applied | GrantState::Revoking)
            })
            .collect();
        entries.sort_by_key(|entry| entry.sequence);
        for entry in entries {
            if let Some(delta) = &entry.delta {
                descriptor = descriptor.add(delta)?;
            }
        }
        Ok(descriptor)
    }
    fn pending(&self, root: &str) -> bool {
        self.grants.values().any(|entry| {
            entry.root == root && matches!(entry.state, GrantState::Prepared | GrantState::Revoking)
        })
    }
    /// Publish the end of a pending transition whose write landed as
    /// `observed`. A newly set SE_DACL_AUTO_INHERITED on a baseline without it
    /// is latched on the root in the same record; the whole projection must
    /// then equal the observed descriptor or nothing is published.
    fn settle(&self, id: &str, observed: &acl::Descriptor) -> io::Result<Self> {
        let mut next = self.clone();
        let entry = next
            .grants
            .get_mut(id)
            .ok_or_else(|| invalid("Unknown grant ID"))?;
        entry.state = match entry.state {
            GrantState::Prepared => GrantState::Applied,
            GrantState::Revoking => GrantState::Revoked,
            GrantState::Applied | GrantState::Revoked => {
                return Err(invalid("Grant transition is not pending"));
            }
        };
        let root = entry.root.clone();
        let record = next
            .roots
            .get_mut(&root)
            .ok_or_else(|| invalid("Missing grant root"))?;
        if observed.control & acl::AUTO_INHERITED != 0
            && record.baseline.control & acl::AUTO_INHERITED == 0
        {
            record.auto_inherited = true;
        }
        if next.expected(&root, None)? != *observed {
            return Err(invalid(
                "Grant publication would not match the observed root descriptor",
            ));
        }
        next.validate()?;
        Ok(next)
    }
    /// Move a Prepared or Applied grant to Revoking against the observed root.
    /// A Prepared transition recorded before its root latched may have landed
    /// with only SE_DACL_AUTO_INHERITED newly set (a crash after
    /// SetSecurityInfo, before Applied); it is revoked directly, because
    /// publishing Applied first could leave a usable grant after a crash.
    fn revoking(&self, id: &str, current: &acl::Descriptor) -> io::Result<Self> {
        let mut entry = self
            .grants
            .get(id)
            .cloned()
            .ok_or_else(|| invalid("Unknown grant ID"))?;
        let prepared = match entry.state {
            GrantState::Prepared => true,
            GrantState::Applied => false,
            GrantState::Revoking | GrantState::Revoked => {
                return Err(invalid("Grant is already being revoked"));
            }
        };
        let mut with_grant = if prepared {
            entry.transition_after()?
        } else {
            self.expected(&entry.root, None)?
        };
        let mut after = self.expected(&entry.root, Some(id))?;
        let mut latch = false;
        if *current != with_grant && !(prepared && *current == after) {
            let latchable = prepared
                && entry.delta.is_some()
                && !self
                    .roots
                    .get(&entry.root)
                    .ok_or_else(|| invalid("Missing grant root"))?
                    .auto_inherited
                && with_grant.control & acl::AUTO_INHERITED == 0;
            if !(latchable && (*current == with_grant.latched() || *current == after.latched())) {
                return Err(invalid("Descriptor drift before revoke; no changes made"));
            }
            with_grant = with_grant.latched();
            after = after.latched();
            latch = true;
        }
        let root = entry.root.clone();
        entry.state = GrantState::Revoking;
        entry.transition_before = with_grant;
        entry.after_digest = after.digest()?;
        let mut next = self.clone();
        next.grants.insert(id.to_owned(), entry);
        if latch {
            next.roots
                .get_mut(&root)
                .ok_or_else(|| invalid("Missing grant root"))?
                .auto_inherited = true;
        }
        next.validate()?;
        Ok(next)
    }
}

/// Public list output deliberately excludes SIDs, descriptors and credential state.
#[derive(Clone, Debug)]
pub struct GrantView {
    pub id: String,
    pub root: PathBuf,
    pub state: GrantState,
}
/// Exclusive private journal owner. The profile owner separately serializes
/// grant mutations against its live process jobs, including pending cleanup.
pub struct GrantJournal {
    storage: Storage,
    journal: Journal,
    snapshot: Option<(Vec<u8>, Version)>,
}
impl GrantJournal {
    pub fn inspect(state_directory: &Path) -> Result<Vec<GrantView>, SandboxError> {
        (|| -> io::Result<Vec<GrantView>> {
            let Some((bytes, _)) = Storage::inspect(state_directory, FILE)? else {
                return Ok(Vec::new());
            };
            let journal: Journal = serde_json::from_slice(&bytes)?;
            journal.validate()?;
            Ok(journal
                .grants
                .values()
                .map(|entry| GrantView {
                    id: entry.id.clone(),
                    root: journal.roots[&entry.root].path.clone(),
                    state: entry.state,
                })
                .collect())
        })()
        .map_err(enforced)
    }
    pub fn binding_for(&self, id: &str) -> Result<ProfileBinding, SandboxError> {
        self.verify().map_err(enforced)?;
        self.journal
            .grants
            .get(id)
            .map(|entry| entry.profile.clone())
            .ok_or_else(|| enforced(invalid("Unknown grant ID")))
    }
    pub(super) fn state_identity(&self) -> WindowsFileIdentity {
        self.storage.identity()
    }
    pub(super) fn require_profile_unused(&self, binding: &ProfileBinding) -> io::Result<()> {
        self.verify()?;
        if self
            .journal
            .grants
            .values()
            .any(|entry| entry.profile.name == binding.name && entry.state != GrantState::Revoked)
            || self
                .journal
                .leases
                .values()
                .any(|entry| entry.profile.name == binding.name && !entry.closed)
        {
            return Err(invalid("Profile still referenced by grants or children"));
        }
        Ok(())
    }
    pub fn prepare_execution(
        mut self,
        profile: &BoundProfile,
        ids: &[String],
    ) -> Result<ExecutionPermit, SandboxError> {
        preflight()?;
        self.recover_execution_refs().map_err(enforced)?;
        runtime::permit(self, profile, ids).map_err(enforced)
    }
    pub fn recover_execution_refs(&mut self) -> io::Result<()> {
        self.verify()?;
        let pending: Vec<_> = self
            .journal
            .leases
            .values()
            .filter(|entry| !entry.closed)
            .cloned()
            .collect();
        for entry in pending {
            runtime::recover(&entry)?;
            self.journal
                .leases
                .get_mut(&entry.id)
                .expect("known lease")
                .closed = true;
            self.save()?;
        }
        Ok(())
    }
    pub fn open(state_directory: &Path) -> Result<Self, SandboxError> {
        preflight()?;
        Self::open_inner(state_directory).map_err(enforced)
    }
    fn open_inner(path: &Path) -> io::Result<Self> {
        let storage = Storage::open_named(path, FILE, LOCK)?;
        let snapshot = storage.read()?;
        let journal = match &snapshot {
            Some((body, _)) => serde_json::from_slice(body)?,
            None => Journal::empty(),
        };
        journal.validate()?;
        Ok(Self {
            storage,
            journal,
            snapshot,
        })
    }
    fn verify(&self) -> io::Result<()> {
        if self.storage.read()? != self.snapshot {
            return Err(invalid("Grant journal generation changed"));
        }
        self.journal.validate()
    }
    fn save(&mut self) -> io::Result<()> {
        self.journal.validate()?;
        self.snapshot = self.storage.publish(&self.journal, &self.snapshot)?;
        Ok(())
    }
    pub fn list(&self) -> Result<Vec<GrantView>, SandboxError> {
        self.verify().map_err(enforced)?;
        Ok(self
            .journal
            .grants
            .values()
            .map(|entry| GrantView {
                id: entry.id.clone(),
                root: self.journal.roots[&entry.root].path.clone(),
                state: entry.state,
            })
            .collect())
    }
    pub fn ensure_project(&mut self, profile: &BoundProfile) -> Result<String, SandboxError> {
        let right = match profile.mode() {
            ProfileMode::ReadOnly => Right::ReadExecute,
            ProfileMode::WorkspaceWrite => Right::Modify,
        };
        self.ensure(profile, profile.root(), right)
            .map_err(enforced)
    }
    /// Only a trusted user-config/helper-stage owner may supply this pin; it
    /// must never come from model output, PATH, or project configuration.
    pub fn ensure_readable(
        &mut self,
        profile: &BoundProfile,
        root: &WindowsPinnedDirectory,
    ) -> Result<String, SandboxError> {
        self.ensure(profile, root, Right::ReadExecute)
            .map_err(enforced)
    }
    fn ensure(
        &mut self,
        profile: &BoundProfile,
        pin: &WindowsPinnedDirectory,
        right: Right,
    ) -> io::Result<String> {
        preflight().map_err(|error| invalid(&error.to_string()))?;
        self.recover_execution_refs()?;
        let _mutation = profile.begin_mutation()?;
        self.verify()?;
        let binding = profile.binding()?;
        if profile.state_identity() != self.storage.identity() {
            return Err(invalid("Profile and grant journal state differ"));
        }
        admit_target(pin, &self.storage)?;
        let root_key = key(pin.identity())?;
        if self.journal.pending(&root_key) {
            return Err(invalid(
                "Grant root has an unresolved transition; reconcile first",
            ));
        }
        let handle = pin.open_security().map_err(protection)?;
        let current = acl::read(&handle)?;
        if !current.admissible() {
            return Err(invalid(
                "Grant root must have a protected DACL with explicit ACEs only; no changes made",
            ));
        }
        let path = PathBuf::from(super::profiles::canonical(pin)?);
        if let Some(root) = self.journal.roots.get(&root_key)
            && (root.path != path
                || root.identity != pin.identity()
                || self.journal.expected(&root_key, None)? != current)
        {
            return Err(invalid(
                "Grant root descriptor/identity drift; no repair performed",
            ));
        }
        if let Some(entry) = self.journal.grants.values().find(|entry| {
            entry.root == root_key
                && entry.profile == binding
                && entry.right == right
                && entry.state == GrantState::Applied
        }) {
            return Ok(entry.id.clone());
        }
        if self.journal.grants.len() >= MAX_GRANTS {
            return Err(invalid("Grant journal is full"));
        }
        let sid = profile.sid_bytes()?;
        if current.has_excess(&sid, right.mask()) {
            return Err(invalid(
                "Existing profile permissions exceed the requested root rights",
            ));
        }
        let root = self.journal.roots.get(&root_key).cloned().unwrap_or(Root {
            path,
            identity: pin.identity(),
            baseline: current.clone(),
            auto_inherited: false,
        });
        root.baseline.validate()?;
        let ace = acl::allow(&sid, right.mask())?;
        let delta = (!root.baseline.aces.contains(&ace)).then_some(ace);
        let after = match &delta {
            Some(delta) => current.add(delta)?,
            None => current.clone(),
        };
        let id = operation_id()?;
        if self.journal.grants.contains_key(&id) {
            return Err(invalid("Grant operation ID collision"));
        }
        let sequence = self
            .journal
            .grants
            .values()
            .map(|entry| entry.sequence)
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| invalid("Grant sequence overflow"))?;
        let entry = Entry {
            id: id.clone(),
            sequence,
            root: root_key.clone(),
            profile: binding,
            sid,
            right,
            state: GrantState::Prepared,
            before_digest: current.digest()?,
            original_before: current.clone(),
            delta,
            transition_before: current,
            after_digest: after.digest()?,
        };
        self.journal.roots.insert(root_key, root);
        self.journal.grants.insert(id.clone(), entry);
        self.save()?;
        fail_point("grant_before_acl")?;
        self.reconcile_mutation(&id, profile, &handle)?;
        Ok(id)
    }
    fn bound_handle(
        &self,
        entry: &Entry,
        profile: &BoundProfile,
    ) -> io::Result<WindowsDirectorySecurity> {
        if profile.binding()? != entry.profile {
            return Err(invalid("Grant profile generation differs"));
        }
        let root = self
            .journal
            .roots
            .get(&entry.root)
            .ok_or_else(|| invalid("Missing grant root"))?;
        let pin = WindowsPinnedDirectory::open_existing(&root.path).map_err(protection)?;
        if pin.identity() != root.identity
            || Path::new(&super::profiles::canonical(&pin)?) != root.path
        {
            return Err(invalid("Grant root identity/path changed"));
        }
        pin.open_security().map_err(protection)
    }
    /// Resolve only the two recorded sides of a transition; unknown drift is an error.
    pub fn reconcile(&mut self, id: &str, profile: &BoundProfile) -> Result<(), SandboxError> {
        (|| -> io::Result<()> {
            preflight().map_err(|e| invalid(&e.to_string()))?;
            self.recover_execution_refs()?;
            let _mutation = profile.begin_mutation()?;
            self.verify()?;
            let entry = self
                .journal
                .grants
                .get(id)
                .cloned()
                .ok_or_else(|| invalid("Unknown grant ID"))?;
            let handle = self.bound_handle(&entry, profile)?;
            self.reconcile_mutation(id, profile, &handle)
        })()
        .map_err(enforced)
    }
    fn reconcile_mutation(
        &mut self,
        id: &str,
        profile: &BoundProfile,
        handle: &WindowsDirectorySecurity,
    ) -> io::Result<()> {
        profile.verify()?;
        self.verify()?;
        let entry = self
            .journal
            .grants
            .get(id)
            .cloned()
            .ok_or_else(|| invalid("Unknown grant ID"))?;
        let root = &self.journal.roots[&entry.root];
        if handle.identity() != root.identity {
            return Err(invalid("Grant handle identity changed"));
        }
        match entry.state {
            GrantState::Applied | GrantState::Revoked => {
                if acl::read(handle)? != self.journal.expected(&entry.root, None)? {
                    return Err(invalid("Grant descriptor drift; no repair performed"));
                }
                return Ok(());
            }
            GrantState::Prepared | GrantState::Revoking => {}
        }
        let after = entry.transition_after()?;
        let expected_other = self.journal.expected(&entry.root, Some(id))?;
        if (entry.state == GrantState::Prepared && expected_other != entry.transition_before)
            || (entry.state == GrantState::Revoking && expected_other != after)
        {
            return Err(invalid(
                "Recorded grant transition conflicts with other grants",
            ));
        }
        let current = acl::read(handle)?;
        let target = entry.recovery_target(&current, root.auto_inherited)?;
        // Retry the recorded inheritable delta even when the root is already
        // at the after-side: an interrupted SDK call may not have completed
        // propagation to existing children. Unowned preexisting ACEs are untouched.
        let observed = if entry.delta.is_some() {
            acl::write(handle, &current, &target)?
        } else {
            current
        };
        fail_point("grant_after_acl")?;
        handle.revalidate().map_err(protection)?;
        profile.verify()?;
        if acl::read(handle)? != observed {
            return Err(invalid("Grant readback changed before publication"));
        }
        fail_point("grant_before_publication")?;
        self.journal = self.journal.settle(id, &observed)?;
        self.save()
    }
    /// The caller must display the returned list target and obtain explicit user
    /// confirmation before invoking revoke. No prompt/provider is consulted here.
    pub fn revoke(&mut self, id: &str, profile: &BoundProfile) -> Result<(), SandboxError> {
        (|| -> io::Result<()> {
            preflight().map_err(|error| invalid(&error.to_string()))?;
            self.recover_execution_refs()?;
            let _mutation = profile.begin_mutation()?;
            self.verify()?;
            let entry = self
                .journal
                .grants
                .get(id)
                .cloned()
                .ok_or_else(|| invalid("Unknown grant ID"))?;
            let handle = self.bound_handle(&entry, profile)?;
            if matches!(entry.state, GrantState::Revoking | GrantState::Revoked) {
                return self.reconcile_mutation(id, profile, &handle);
            }
            if self.journal.grants.values().any(|other| {
                other.root == entry.root
                    && other.id != id
                    && matches!(other.state, GrantState::Prepared | GrantState::Revoking)
            }) {
                return Err(invalid("Grant root has another unresolved transition"));
            }
            let current = acl::read(&handle)?;
            self.journal = self.journal.revoking(id, &current)?;
            self.save()?;
            fail_point("grant_revoke_prepared")?;
            self.reconcile_mutation(id, profile, &handle)
        })()
        .map_err(enforced)
    }
}
pub(super) fn path_contains(root: &Path, path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    let root: Vec<_> = root.as_os_str().encode_wide().collect();
    let path: Vec<_> = path.as_os_str().encode_wide().collect();
    let mut len = root.len();
    while len > 0 && root[len - 1] == b'\\' as u16 {
        len -= 1;
    }
    if len == 0 || path.len() < len || !(path.len() == len || path[len] == b'\\' as u16) {
        return false;
    }
    unsafe {
        windows_sys::Win32::Globalization::CompareStringOrdinal(
            root.as_ptr(),
            len as i32,
            path.as_ptr(),
            len as i32,
            1,
        ) == windows_sys::Win32::Globalization::CSTR_EQUAL
    }
}
pub(super) fn validate_stage_access(
    anchor: &WindowsPinnedDirectory,
    directory: &WindowsPinnedDirectory,
    file: &polaris_auth::protection::WindowsPinnedFile,
) -> io::Result<()> {
    let owner = acl::read(&anchor.open_security().map_err(protection)?)?.owner;
    let directory_descriptor = acl::read(&directory.open_security().map_err(protection)?)?;
    if directory_descriptor.control & 0x1000 == 0 {
        return Err(invalid("Staged helper directory must protect its DACL"));
    }
    let file_descriptor = acl::read_file(file)?;
    if file_descriptor.control & 0x1000 != 0 {
        return Err(invalid(
            "Staged helper image must accept inherited RX grants",
        ));
    }
    for descriptor in [directory_descriptor, file_descriptor] {
        if descriptor.owner != owner {
            return Err(invalid("Staged helper owner differs"));
        }
        let mut trusted = std::collections::BTreeSet::new();
        for ace in &descriptor.aces {
            let sid = acl::sid_text(&ace[8..])?;
            let mask = u32::from_le_bytes(ace[4..8].try_into().expect("ACE mask"));
            if ace[0] != 0 || ace[1] & !0x13 != 0 {
                return Err(invalid("Unsupported staged helper ACE"));
            }
            if ace[8..] == owner || sid == "S-1-5-18" || sid == "S-1-5-32-544" {
                if mask != 0x001f_01ff || !trusted.insert(sid) {
                    return Err(invalid("Staged helper trusted rights differ"));
                }
            } else if !sid.starts_with("S-1-15-2-") || mask != acl::READ_EXECUTE {
                return Err(invalid(
                    "Staged helper grants unexpected write/access rights",
                ));
            }
        }
        if trusted.len() != 3 {
            return Err(invalid("Staged helper private principals missing"));
        }
    }
    Ok(())
}
fn admit_target(pin: &WindowsPinnedDirectory, state: &Storage) -> io::Result<()> {
    if pin.identity() == state.identity() {
        return Err(invalid("Host state cannot be a grant target"));
    }
    let target = PathBuf::from(super::profiles::canonical(pin)?);
    let state_path = PathBuf::from(state.canonical()?);
    let home = polaris_auth::protection::trusted_windows_user_home()
        .map_err(|_| invalid("Trusted host home unavailable before grant"))?;
    let home_pin = WindowsPinnedDirectory::open_existing(&home).map_err(protection)?;
    let home = PathBuf::from(super::profiles::canonical(&home_pin)?);
    let exe_path = std::env::current_exe()?;
    let exe_parent = exe_path
        .parent()
        .ok_or_else(|| invalid("Host image has no parent"))?;
    let exe_pin = WindowsPinnedDirectory::open_existing(exe_parent).map_err(protection)?;
    let exe = PathBuf::from(super::profiles::canonical(&exe_pin)?).join(
        exe_path
            .file_name()
            .ok_or_else(|| invalid("Host image has no basename"))?,
    );
    admit_paths(&target, &state_path, &home, &exe)
}
fn admit_paths(target: &Path, state: &Path, home: &Path, exe: &Path) -> io::Result<()> {
    if path_contains(state, target) || path_contains(target, state) {
        return Err(invalid("Grant overlaps protected host state"));
    }
    // Construct lexical protected names beneath the pinned, canonical home.
    // Never open/enumerate credential directories to decide this boundary.
    for name in [
        ".polaris",
        ".ssh",
        ".gnupg",
        ".aws",
        ".docker",
        ".kube",
        r".config\gcloud",
        r"AppData\Roaming\gcloud",
        r".cargo\credentials",
        r".cargo\credentials.toml",
        ".git-credentials",
        ".netrc",
        ".npmrc",
        ".pypirc",
    ] {
        let protected = home.join(name);
        if path_contains(&protected, target) || path_contains(target, &protected) {
            return Err(invalid(
                "Grant overlaps protected host authentication/key namespace",
            ));
        }
    }
    if path_contains(target, exe) {
        return Err(invalid("Grant contains the running host image"));
    }
    Ok(())
}
fn fail_point(_name: &str) -> io::Result<()> {
    #[cfg(test)]
    if std::env::var("POLARIS_WINDOWS_GRANT_FAIL_POINT").as_deref() == Ok(_name) {
        std::process::exit(37);
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::windows) mod live_tests;
#[cfg(test)]
mod tests;
