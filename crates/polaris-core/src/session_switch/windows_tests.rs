//! Windows session-switch moves, descriptor refusal and reopen recovery on native storage.
use super::*;
use crate::project_mutation::ProjectMutationOwnerV1;
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    path::PathBuf,
};

struct Fixture {
    _serial: std::sync::MutexGuard<'static, ()>,
    previous: Option<OsString>,
    project: PathBuf,
    state: PathBuf,
    data: PathBuf,
    effects: Option<ManagementEffectStoreV1>,
    lease: Option<ProjectMutationLeaseV1>,
}
impl Fixture {
    fn new() -> Self {
        let serial = crate::project::DATA_DIR_SERIAL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let base = PathBuf::from(std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").unwrap());
        let fixture = tempfile::Builder::new()
            .prefix("switch-native-")
            .tempdir_in(base)
            .unwrap()
            .keep();
        let root = fixture.join("private");
        WindowsPrivateRoot::create_new(&root).unwrap();
        let pin = WindowsFamilyDirectory::open_existing(&root).unwrap();
        pin.child(OsStr::new("project"), true).unwrap();
        fs::create_dir(root.join("project/.git")).unwrap();
        let project = root.join("project").canonicalize().unwrap();
        let data_pin = pin.child(OsStr::new("data"), true).unwrap();
        let states = data_pin.child(OsStr::new("state"), true).unwrap();
        let id = crate::project::project_id(&project);
        states.child(OsStr::new(&id), true).unwrap();
        let data = root.join("data");
        let state = data.join("state").join(id);
        let previous = std::env::var_os("POLARIS_DATA_DIR");
        unsafe { std::env::set_var("POLARIS_DATA_DIR", &data) };
        let mut f = Self {
            _serial: serial,
            previous,
            project,
            state,
            data,
            effects: None,
            lease: None,
        };
        f.reopen();
        f
    }
    fn reopen(&mut self) {
        self.effects.take();
        self.lease.take();
        let lease =
            ProjectMutationOwnerV1::at_store_root_for_test(&self.state.join("rewind-workspace"))
                .unwrap()
                .try_mutation()
                .unwrap();
        self.effects = Some(
            ManagementEffectStoreV1::open_at_state_dir(&self.project, &self.state, &lease).unwrap(),
        );
        self.lease = Some(lease);
    }
    fn owner(&self) -> SessionSwitchOwner<'_> {
        SessionSwitchOwner {
            effects: self.effects.as_ref().unwrap(),
            lease: self.lease.as_ref().unwrap(),
            state_dir: &self.state,
        }
    }
    fn descriptor(&self) -> SwitchDescriptor {
        let id = new_operation_id().unwrap();
        let child = id.child_session_id();
        let state = PersistedSession::new_state(
            self.project.to_str().unwrap(),
            &child,
            HistoryMode::Legacy,
            None,
        )
        .unwrap();
        SwitchDescriptor {
            version: 1,
            operation_id: id,
            inventory: "T06".into(),
            child_id: child,
            project: self.owner().effects.project_scope_hash(),
            source_id: None,
            source_epoch: 0,
            source_generation: 0,
            source_raw_hash: None,
            initial_state_hash: None,
            expected_state_hash: state_hash(&state).unwrap(),
            expected_raw_hash: content_hash(&[]),
        }
    }
    fn prepare(&self, started: bool) -> SwitchDescriptor {
        let descriptor = self.descriptor();
        let bytes = write_descriptor(&self.state, &descriptor).unwrap();
        let owner = self.owner();
        let prepared = owner
            .prepare(owner.request(
                descriptor.operation_id,
                ManagementInventoryIdV1::parse("T06").unwrap(),
                None,
                0,
                0,
                &bytes,
            ))
            .unwrap();
        if started {
            owner.effects.start(owner.lease, &prepared).unwrap();
        }
        descriptor
    }
    fn partial(&self, id: &str, private: bool) -> PathBuf {
        let data = WindowsFamilyDirectory::open_existing(&self.data).unwrap();
        let sessions = data.child(OsStr::new("sessions-v2"), true).unwrap();
        let child = sessions.child(OsStr::new(id), true).unwrap();
        let path = self.data.join("sessions-v2").join(id);
        if private {
            let mut file = child
                .open_file(OsStr::new("raw.jsonl"), true, true)
                .unwrap();
            file.write_all(b"partial retained bytes").unwrap();
            file.sync_all().unwrap();
        } else {
            fs::write(path.join("raw.jsonl"), b"foreign retained bytes").unwrap();
        }
        path
    }
    fn recover(&self) -> Result<(), SessionSwitchError> {
        self.owner().recover(
            &self.data,
            &self.data.join("memory.sqlite3"),
            self.project.to_str().unwrap(),
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        unsafe {
            match &self.previous {
                Some(v) => std::env::set_var("POLARIS_DATA_DIR", v),
                None => std::env::remove_var("POLARIS_DATA_DIR"),
            }
        }
    }
}
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, p: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for e in fs::read_dir(p).unwrap() {
            let p = e.unwrap().path();
            let k = p.strip_prefix(root).unwrap().into();
            if p.is_dir() {
                out.insert(k, None);
                walk(root, &p, out);
            } else {
                let b = if fs::metadata(&p).unwrap().len() == 0 {
                    vec![]
                } else {
                    fs::read(&p).unwrap()
                };
                out.insert(k, Some(b));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
#[test]
fn windows_switch_native_move_retains_id_and_refuses_pins_and_collision() {
    let f = Fixture::new();
    let root = WindowsFamilyDirectory::open_existing(&f.data).unwrap();
    let sources = root.child(OsStr::new("sources"), true).unwrap();
    let targets = root.child(OsStr::new("targets"), true).unwrap();
    let child = sources.child(OsStr::new("child"), true).unwrap();
    let id = child.identity();
    let mut file = child.open_file(OsStr::new("payload"), true, true).unwrap();
    file.write_all(b"payload").unwrap();
    file.sync_all().unwrap();
    drop(file);
    let before = tree(&f.data);
    assert!(
        sources
            .move_child_no_clobber(OsStr::new("child"), &targets, OsStr::new("moved"))
            .is_err()
    );
    assert_eq!(tree(&f.data), before);
    drop(child);
    sources
        .move_child_no_clobber(OsStr::new("child"), &targets, OsStr::new("moved"))
        .unwrap();
    assert_eq!(
        targets
            .child(OsStr::new("moved"), false)
            .unwrap()
            .identity(),
        id
    );
    assert_eq!(
        fs::read(f.data.join("targets/moved/payload")).unwrap(),
        b"payload"
    );
    assert!(!f.data.join("sources/child").exists());
    sources.child(OsStr::new("other"), true).unwrap();
    let before = tree(&f.data);
    assert!(
        sources
            .move_child_no_clobber(OsStr::new("other"), &targets, OsStr::new("moved"))
            .is_err()
    );
    assert_eq!(tree(&f.data), before);
}
#[test]
fn windows_switch_native_descriptor_collision_tamper_and_foreign_refuse() {
    let f = Fixture::new();
    let d = f.prepare(false);
    let effect = f.owner().effects.effect(d.operation_id).unwrap().unwrap();
    read_descriptor(&f.state, &effect, d.project).unwrap();
    let before = tree(&f.state);
    assert!(write_descriptor(&f.state, &d).is_err());
    assert_eq!(tree(&f.state), before);
    let path = f
        .state
        .join("session-switches-v1")
        .join(format!("{}.json", d.operation_id.as_hex()));
    let mut bytes = fs::read(&path).unwrap();
    bytes.push(b' ');
    fs::write(&path, bytes).unwrap();
    let before = tree(&f.state);
    assert!(read_descriptor(&f.state, &effect, d.project).is_err());
    assert_eq!(tree(&f.state), before);
    drop(f);
    let f = Fixture::new();
    fs::create_dir(f.state.join("session-switches-v1")).unwrap();
    let before = tree(&f.state);
    assert!(write_descriptor(&f.state, &f.descriptor()).is_err());
    assert_eq!(tree(&f.state), before);
}
#[test]
fn windows_switch_native_reopen_prepared_denies_without_child() {
    let mut f = Fixture::new();
    let d = f.prepare(false);
    f.reopen();
    f.recover().unwrap();
    assert!(matches!(
        f.owner()
            .effects
            .effect(d.operation_id)
            .unwrap()
            .unwrap()
            .state,
        ManagementEffectStateV1::Denied { .. }
    ));
    let before = tree(&f.data);
    f.recover().unwrap();
    assert_eq!(tree(&f.data), before);
}
#[test]
fn windows_switch_native_reopen_started_absence_never_replays() {
    let mut f = Fixture::new();
    let d = f.prepare(true);
    f.reopen();
    f.recover().unwrap();
    assert!(
        f.owner()
            .effects
            .effect(d.operation_id)
            .unwrap()
            .unwrap()
            .state
            .is_terminal()
    );
    assert!(!f.data.join("sessions-v2").exists());
}
#[test]
fn windows_switch_native_reopen_partial_quarantines_and_retains_bytes() {
    let mut f = Fixture::new();
    let d = f.prepare(true);
    let child = f.partial(&d.child_id, true);
    let id = WindowsFamilyDirectory::open_existing(&child)
        .unwrap()
        .identity();
    f.reopen();
    f.recover().unwrap();
    let orphan = f
        .data
        .join("session-switch-orphans-v1")
        .join(d.operation_id.as_hex());
    assert!(!child.exists());
    assert_eq!(
        WindowsFamilyDirectory::open_existing(&orphan)
            .unwrap()
            .identity(),
        id
    );
    assert_eq!(
        fs::read(orphan.join("raw.jsonl")).unwrap(),
        b"partial retained bytes"
    );
    assert!(
        f.owner()
            .effects
            .effect(d.operation_id)
            .unwrap()
            .unwrap()
            .state
            .is_terminal()
    );
    let before = tree(&f.data);
    f.recover().unwrap();
    assert_eq!(tree(&f.data), before);
}
#[test]
fn windows_switch_native_reopen_completed_child_repairs_family() {
    let mut f = Fixture::new();
    let d = f.prepare(true);
    let child = PersistedSession::create_with_id(
        &f.data,
        &f.data.join("memory.sqlite3"),
        f.project.to_str().unwrap(),
        &d.child_id,
        HistoryMode::Legacy,
        None,
    )
    .unwrap();
    let snapshot = child.snapshot().unwrap();
    drop(child);
    f.reopen();
    f.recover().unwrap();
    assert!(matches!(
        f.owner()
            .effects
            .effect(d.operation_id)
            .unwrap()
            .unwrap()
            .state,
        ManagementEffectStateV1::Completed { .. }
    ));
    let child = PersistedSession::open(
        &f.data,
        &f.data.join("memory.sqlite3"),
        f.project.to_str().unwrap(),
        &d.child_id,
    )
    .unwrap();
    assert_eq!(child.snapshot().unwrap().raw_hash, snapshot.raw_hash);
    assert!(
        SessionManagerStore::inspect_family_owned(
            &family_root(&f.state).unwrap(),
            &SessionId::new(&d.child_id).unwrap()
        )
        .unwrap()
        .is_some()
    );
}
#[test]
fn windows_switch_native_reopen_move_before_receipt_reconciles() {
    let mut f = Fixture::new();
    let d = f.prepare(true);
    let child = f.partial(&d.child_id, true);
    let orphans = ensure_orphan_root(&f.data).unwrap();
    quarantine_child(
        &f.data.join("sessions-v2"),
        &child,
        &orphans,
        &orphans.join(d.operation_id.as_hex()),
    )
    .unwrap();
    f.reopen();
    f.recover().unwrap();
    assert!(
        f.owner()
            .effects
            .effect(d.operation_id)
            .unwrap()
            .unwrap()
            .state
            .is_terminal()
    );
    assert!(!child.exists());
}
#[test]
fn windows_switch_native_foreign_partial_refuses_before_orphan_creation() {
    let mut f = Fixture::new();
    let d = f.prepare(true);
    f.partial(&d.child_id, false);
    f.reopen();
    let before = tree(&f.data);
    assert!(matches!(f.recover(), Err(SessionSwitchError::Session(_))));
    assert_eq!(tree(&f.data), before);
    assert!(!f.data.join("session-switch-orphans-v1").exists());
}
