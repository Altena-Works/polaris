//! Native read capabilities for existing canonical apply-intent evidence.
//! Descriptor identities are wire evidence, never Windows filesystem authority.
use super::*;
use crate::project_mutation::{ProjectMutationLeaseV1, ProjectReadLeaseV1};
use polaris_auth::{
    AuthError,
    protection::{WindowsFamilyDirectory, WindowsFamilyFile},
};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::OsStr,
    io::{Read, Seek, SeekFrom},
    sync::Arc,
};

type Version = (polaris_auth::protection::WindowsFileIdentity, u64, i64, i64);
type Layout = (Arc<WindowsFamilyDirectory>, Vec<String>, usize);
#[derive(Debug)]
struct FilePin {
    file: WindowsFamilyFile,
    version: Version,
    hash: Hash,
}
#[derive(Debug)]
pub(super) struct Proof {
    state_path: std::path::PathBuf,
    ancestors: Vec<Arc<WindowsFamilyDirectory>>,
    layout: Vec<Layout>,
    files: BTreeMap<String, Arc<FilePin>>,
    fingerprint: Hash,
}
fn error(error: AuthError) -> ApplyIntentError {
    match error {
        AuthError::Io(error) => error.into(),
        _ => ApplyIntentError::Invalid("unsafe native intent storage"),
    }
}
fn names(directory: &WindowsFamilyDirectory, maximum: usize) -> Result<Vec<String>> {
    directory
        .entries(maximum)
        .map_err(error)?
        .into_iter()
        .map(|entry| {
            entry
                .name
                .into_string()
                .map_err(|_| ApplyIntentError::Invalid("intent filename encoding"))
        })
        .collect()
}
fn bytes(file: &WindowsFamilyFile, maximum: u64) -> Result<(Version, Vec<u8>)> {
    let version = file.version()?;
    if version.1 > maximum {
        return Err(ApplyIntentError::TooLarge {
            actual: version.1,
            maximum,
        });
    }
    let mut reader = file.try_clone()?;
    reader.seek(SeekFrom::Start(0))?;
    let mut body = Vec::new();
    reader.take(version.1).read_to_end(&mut body)?;
    if body.len() as u64 != version.1 || file.version()? != version {
        return Err(ApplyIntentError::Invalid("intent file changed"));
    }
    Ok((version, body))
}
fn fingerprint(intent: &InspectedApplyIntentV1) -> Result<Hash> {
    Ok(Hash::digest(&serde_json::to_vec(&(
        &intent.request,
        &intent.source_before,
        &intent.d27_source_binding,
        &intent.generations,
        &intent.pending_generation,
        &intent.seal,
    ))?))
}
fn verify_files(
    ancestors: &[Arc<WindowsFamilyDirectory>],
    layout: &[Layout],
    files: &BTreeMap<String, Arc<FilePin>>,
) -> Result<()> {
    for directory in ancestors {
        directory.revalidate().map_err(error)?;
    }
    for (directory, expected, maximum) in layout {
        if names(directory, *maximum)? != *expected {
            return Err(ApplyIntentError::Invalid("intent layout changed"));
        }
    }
    let directory = ancestors
        .last()
        .ok_or(ApplyIntentError::Invalid("missing intent directory"))?;
    for (name, pin) in files {
        let named = directory
            .open_file(OsStr::new(name), false, false)
            .map_err(error)?;
        let (version, body) = bytes(&pin.file, pin.version.1)?;
        if named.version()? != pin.version
            || version != pin.version
            || Hash::digest(&body) != pin.hash
        {
            return Err(ApplyIntentError::Invalid("intent snapshot changed"));
        }
    }
    Ok(())
}
impl Proof {
    fn verify(&self, intent: &InspectedApplyIntentV1) -> Result<()> {
        crate::windows_fs::verify_store_entry(&self.state_path)?;
        verify_files(&self.ancestors, &self.layout, &self.files)?;
        if fingerprint(intent)? != self.fingerprint {
            return Err(ApplyIntentError::Invalid(
                "inspected intent evidence changed",
            ));
        }
        Ok(())
    }
}
struct Reader {
    ancestors: Vec<Arc<WindowsFamilyDirectory>>,
    layout: Vec<Layout>,
    files: RefCell<BTreeMap<String, Arc<FilePin>>>,
}

/// Only a read admission: no writer or source-apply capability is exposed.
pub(crate) struct ApplyIntentIdleReadV1<'a> {
    state_path: std::path::PathBuf,
    state: Arc<WindowsFamilyDirectory>,
    root: Option<Arc<WindowsFamilyDirectory>>,
    lease: ProjectReadLeaseV1<'a>,
}
impl<'a> ApplyIntentIdleReadV1<'a> {
    pub(crate) fn inspect(state: &Path, lease: ProjectReadLeaseV1<'a>) -> Result<Self> {
        crate::windows_fs::verify_store_entry(state)?;
        lease
            .verify(state)
            .map_err(|_| ApplyIntentError::Invalid("native project read lease"))?;
        let state_pin = Arc::new(WindowsFamilyDirectory::open_existing(state).map_err(error)?);
        let root = Self::optional_root(&state_pin)?;
        let result = Self {
            state_path: state.into(),
            state: state_pin,
            root,
            lease,
        };
        result.verify()?;
        Ok(result)
    }
    fn optional_root(
        state: &WindowsFamilyDirectory,
    ) -> Result<Option<Arc<WindowsFamilyDirectory>>> {
        match state.child(OsStr::new("apply-intents-v1"), false) {
            Ok(root) => Ok(Some(Arc::new(root))),
            Err(AuthError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(error(e)),
        }
    }
    fn verify(&self) -> Result<()> {
        crate::windows_fs::verify_store_entry(&self.state_path)?;
        self.lease
            .verify(&self.state_path)
            .map_err(|_| ApplyIntentError::Invalid("native project read lease changed"))?;
        self.state.revalidate().map_err(error)?;
        let current = Self::optional_root(&self.state)?;
        match (&self.root, current) {
            (None, None) => Ok(()),
            (Some(root), Some(current)) if root.identity() == current.identity() => {
                root.revalidate().map_err(error)?;
                if names(root, 3)? != ["active", "archive", "staging"] {
                    return Err(ApplyIntentError::Invalid("intent root layout"));
                }
                for name in ["active", "archive", "staging"] {
                    root.child(OsStr::new(name), false).map_err(error)?;
                }
                Ok(())
            }
            _ => Err(ApplyIntentError::Invalid("intent namespace changed")),
        }
    }
    pub(crate) fn require_idle(&self) -> Result<()> {
        self.verify()?;
        let Some(root) = &self.root else {
            return self.verify();
        };
        let staging = root.child(OsStr::new("staging"), false).map_err(error)?;
        let active = root.child(OsStr::new("active"), false).map_err(error)?;
        if !names(&staging, 1)?.is_empty() || !names(&active, 1)?.is_empty() {
            return Err(ApplyIntentError::Invalid("unfinished apply intent"));
        }
        let archive = Arc::new(root.child(OsStr::new("archive"), false).map_err(error)?);
        let keys = names(&archive, 65_536)?;
        let mut readers = Vec::new();
        for key in &keys {
            let digest =
                Hash::from_hex(key).map_err(|_| ApplyIntentError::Invalid("archive key"))?;
            nonzero(digest)?;
            let directory = Arc::new(archive.child(OsStr::new(key), false).map_err(error)?);
            let entries = names(&directory, 18)?;
            let reader = Reader {
                ancestors: vec![
                    self.state.clone(),
                    root.clone(),
                    archive.clone(),
                    directory.clone(),
                ],
                layout: vec![(directory, entries, 18)],
                files: RefCell::new(BTreeMap::new()),
            };
            let inspected = inspect_intent_directory(&reader, true)?;
            if inspected.descriptor().operation_key != digest {
                return Err(ApplyIntentError::Invalid("archive key binding"));
            }
            // Keep full native pins and hashes, rather than duplicate artifact
            // bodies, until the complete archive census has been revalidated.
            readers.push(reader);
        }
        for reader in &readers {
            reader.verify()?;
        }
        archive.revalidate().map_err(error)?;
        active.revalidate().map_err(error)?;
        staging.revalidate().map_err(error)?;
        if names(&archive, 65_536)? != keys
            || !names(&active, 1)?.is_empty()
            || !names(&staging, 1)?.is_empty()
        {
            return Err(ApplyIntentError::Invalid("intent census changed"));
        }
        self.verify()
    }
}
impl IntentArtifacts for Reader {
    fn names(&self, maximum: Option<usize>) -> Result<Vec<String>> {
        names(
            self.ancestors.last().expect("retained intent directory"),
            maximum.unwrap_or(65_536),
        )
    }
    fn read(&self, name: &str, maximum: u64) -> Result<Vec<u8>> {
        let file = self
            .ancestors
            .last()
            .expect("retained intent directory")
            .open_file(OsStr::new(name), false, false)
            .map_err(error)?;
        let (version, body) = bytes(&file, maximum)?;
        let pin = Arc::new(FilePin {
            file,
            version,
            hash: Hash::digest(&body),
        });
        if let Some(previous) = self.files.borrow_mut().insert(name.into(), pin)
            && (previous.version != version || previous.hash != Hash::digest(&body))
        {
            return Err(ApplyIntentError::Invalid("repeated intent read changed"));
        }
        Ok(body)
    }
    fn verify(&self) -> Result<()> {
        verify_files(&self.ancestors, &self.layout, &self.files.borrow())
    }
}

impl InspectedApplyIntentV1 {
    pub(crate) fn windows_state_identity(
        &self,
    ) -> Result<polaris_auth::protection::WindowsFileIdentity> {
        self.verify_windows_snapshot()?;
        Ok(self
            .native_proof
            .as_ref()
            .expect("verified proof")
            .ancestors[0]
            .identity())
    }
    pub(crate) fn verify_windows_no_staging(
        state: &Path,
        lease: &ProjectMutationLeaseV1,
    ) -> Result<()> {
        crate::windows_fs::verify_store_entry(state)?;
        ProjectReadLeaseV1::Mutation(lease)
            .verify(state)
            .map_err(|_| ApplyIntentError::Invalid("native project lease"))?;
        let state_pin = WindowsFamilyDirectory::open_existing(state).map_err(error)?;
        let root = match state_pin.child(OsStr::new("apply-intents-v1"), false) {
            Ok(root) => root,
            Err(AuthError::Io(io)) if io.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(value) => return Err(error(value)),
        };
        let staging = root.child(OsStr::new("staging"), false).map_err(error)?;
        if !names(&staging, 1)?.is_empty() {
            return Err(ApplyIntentError::Invalid("staging apply intent"));
        }
        Ok(())
    }

    /// Reads existing evidence only. This does not dispatch or authorize an apply.
    pub fn inspect_active_windows(
        state: &Path,
        lease: &ProjectMutationLeaseV1,
    ) -> Result<Option<Self>> {
        crate::windows_fs::verify_store_entry(state)?;
        ProjectReadLeaseV1::Mutation(lease)
            .verify(state)
            .map_err(|_| ApplyIntentError::Invalid("native project lease"))?;
        let state_pin = Arc::new(WindowsFamilyDirectory::open_existing(state).map_err(error)?);
        let root = match state_pin.child(OsStr::new("apply-intents-v1"), false) {
            Ok(root) => Arc::new(root),
            Err(AuthError::Io(io)) if io.kind() == std::io::ErrorKind::NotFound => {
                state_pin.revalidate().map_err(error)?;
                ProjectReadLeaseV1::Mutation(lease)
                    .verify(state)
                    .map_err(|_| ApplyIntentError::Invalid("native project lease changed"))?;
                crate::windows_fs::verify_store_entry(state)?;
                return Ok(None);
            }
            Err(value) => return Err(error(value)),
        };
        let root_names = names(&root, 3)?;
        if root_names != ["active", "archive", "staging"] {
            return Err(ApplyIntentError::Invalid("intent root layout"));
        }
        // All required directories are qualified, even for an absent active row.
        root.child(OsStr::new("archive"), false).map_err(error)?;
        root.child(OsStr::new("staging"), false).map_err(error)?;
        let active = Arc::new(root.child(OsStr::new("active"), false).map_err(error)?);
        let active_names = names(&active, 1)?;
        let Some(key) = active_names.first() else {
            active.revalidate().map_err(error)?;
            ProjectReadLeaseV1::Mutation(lease)
                .verify(state)
                .map_err(|_| ApplyIntentError::Invalid("native project lease changed"))?;
            crate::windows_fs::verify_store_entry(state)?;
            return Ok(None);
        };
        let key_hash =
            Hash::from_hex(key).map_err(|_| ApplyIntentError::Invalid("active intent key"))?;
        nonzero(key_hash)?;
        let directory = Arc::new(active.child(OsStr::new(key), false).map_err(error)?);
        let artifact_names = names(&directory, 18)?;
        let layout = vec![
            (root.clone(), root_names, 3),
            (active.clone(), active_names, 1),
            (directory.clone(), artifact_names, 18),
        ];
        let reader = Reader {
            ancestors: vec![state_pin, root, active, directory],
            layout,
            files: RefCell::new(BTreeMap::new()),
        };
        let mut inspected = inspect_intent_directory(&reader, false)?;
        if inspected.descriptor().operation_key != key_hash {
            return Err(ApplyIntentError::Invalid("active descriptor key"));
        }
        ProjectReadLeaseV1::Mutation(lease)
            .verify(state)
            .map_err(|_| ApplyIntentError::Invalid("native project lease changed"))?;
        let proof = Proof {
            state_path: state.into(),
            ancestors: reader.ancestors,
            layout: reader.layout,
            files: reader.files.into_inner(),
            fingerprint: fingerprint(&inspected)?,
        };
        inspected.native_proof = Some(Arc::new(proof));
        inspected.verify_windows_snapshot()?;
        Ok(Some(inspected))
    }
    /// Revalidates retained full native identities, bytes, and the parsed view.
    pub fn verify_windows_snapshot(&self) -> Result<()> {
        self.native_proof
            .as_ref()
            .ok_or(ApplyIntentError::Invalid("unverified native intent"))?
            .verify(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_mutation::ProjectMutationOwnerV1;
    use polaris_auth::protection::WindowsPrivateRoot;
    use std::{
        fs,
        io::Write,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn fixture() -> (PathBuf, ProjectMutationOwnerV1) {
        let base = PathBuf::from(
            std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
        );
        let state = base.join(format!(
            "intent-reader-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        WindowsPrivateRoot::create_new(&state).unwrap();
        let owner = ProjectMutationOwnerV1::at_store_root_for_test(&state.join("rewind-workspace"))
            .unwrap();
        (state, owner)
    }
    fn wire(name: &str) -> Vec<u8> {
        fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/apply-intent-v1-capacity-positive")
                .join(name),
        )
        .unwrap()
    }
    fn publish_fixture(state: &Path) -> PathBuf {
        let zero = wire("generation-00.v1.json");
        let envelope = ApplyIntentEnvelopeV1::from_canonical_bytes(&zero).unwrap();
        let key = envelope.descriptor.as_ref().unwrap().operation_key.as_hex();
        let state_pin = WindowsFamilyDirectory::open_existing(state).unwrap();
        let root = state_pin
            .child(OsStr::new("apply-intents-v1"), true)
            .unwrap();
        for name in ["archive", "staging", "active"] {
            root.child(OsStr::new(name), true).unwrap();
        }
        let leaf = root
            .child(OsStr::new("active"), false)
            .unwrap()
            .child(OsStr::new(&key), true)
            .unwrap();
        for (name, body) in [
            ("request.v1.json", wire("request.v1.json")),
            ("source-before.v1.json", wire("source-before.v1.json")),
            ("g00.v1.json", zero),
        ] {
            let mut file = leaf.open_file(OsStr::new(name), true, true).unwrap();
            file.write_all(&body).unwrap();
            file.sync_all().unwrap();
        }
        leaf.sync_all().unwrap();
        state.join("apply-intents-v1/active").join(key)
    }
    #[test]
    fn windows_intent_reader_absence_never_creates() {
        let (state, owner) = fixture();
        let lease = owner.try_mutation().unwrap();
        assert!(
            InspectedApplyIntentV1::inspect_active_windows(&state, &lease)
                .unwrap()
                .is_none()
        );
        assert!(!state.join("apply-intents-v1").exists());
    }
    #[test]
    fn windows_intent_reader_idle_detects_late_namespace() {
        let (state, owner) = fixture();
        let lease = owner.try_activity().unwrap();
        let read =
            ApplyIntentIdleReadV1::inspect(&state, ProjectReadLeaseV1::Activity(&lease)).unwrap();
        read.require_idle().unwrap();
        assert!(!state.join("apply-intents-v1").exists());
        // Deliberately introduce a fixture artifact outside the owner protocol.
        let parent = WindowsFamilyDirectory::open_existing(&state).unwrap();
        let root = parent.child("apply-intents-v1".as_ref(), true).unwrap();
        for name in ["active", "archive", "staging"] {
            root.child(name.as_ref(), true).unwrap();
        }
        assert!(read.require_idle().is_err());
        ApplyIntentIdleReadV1::inspect(&state, ProjectReadLeaseV1::Activity(&lease))
            .unwrap()
            .require_idle()
            .unwrap();
    }
    #[test]
    fn windows_intent_reader_canonical_bytes_and_native_snapshot() {
        let (state, owner) = fixture();
        let lease = owner.try_mutation().unwrap();
        let path = publish_fixture(&state);
        let inspected = InspectedApplyIntentV1::inspect_active_windows(&state, &lease)
            .unwrap()
            .unwrap();
        assert_eq!(
            inspected.request.canonical_bytes().unwrap(),
            wire("request.v1.json")
        );
        assert_eq!(
            inspected.generations[0].canonical_bytes().unwrap(),
            wire("generation-00.v1.json")
        );
        inspected.verify_windows_snapshot().unwrap();
        assert!(fs::rename(&path, path.with_file_name("moved")).is_err());
        inspected.verify_windows_snapshot().unwrap();
        let mut changed = inspected.clone();
        changed.pending_generation = Some(b"changed parsed view".to_vec());
        assert!(changed.verify_windows_snapshot().is_err());
        inspected.verify_windows_snapshot().unwrap();
    }
    #[test]
    fn windows_intent_reader_tampered_file_is_never_repaired() {
        let (state, owner) = fixture();
        let lease = owner.try_mutation().unwrap();
        let path = publish_fixture(&state);
        let inspected = InspectedApplyIntentV1::inspect_active_windows(&state, &lease)
            .unwrap()
            .unwrap();
        let bad = b"{partial";
        fs::write(path.join("g00.v1.json"), bad).unwrap();
        assert!(inspected.verify_windows_snapshot().is_err());
        assert!(InspectedApplyIntentV1::inspect_active_windows(&state, &lease).is_err());
        assert_eq!(fs::read(path.join("g00.v1.json")).unwrap(), bad);
    }
    #[test]
    fn windows_intent_reader_wrong_lease_preserves_artifacts() {
        let (state, owner) = fixture();
        let _lease = owner.try_mutation().unwrap();
        let path = publish_fixture(&state);
        let (_, other) = fixture();
        let wrong = other.try_mutation().unwrap();
        assert!(InspectedApplyIntentV1::inspect_active_windows(&state, &wrong).is_err());
        assert_eq!(
            fs::read(path.join("g00.v1.json")).unwrap(),
            wire("generation-00.v1.json")
        );
    }
}
