use super::*;
use polaris_auth::protection::WindowsPrivateRoot;

#[test]
fn windows_grant_unit_runtime_reference_rejects_unresolved_or_foreign_grants() {
    let id = "a".repeat(32);
    let lease_id = "b".repeat(32);
    let mut journal = journal_with(entry(&id, 1, 10, descriptor()));
    journal.grants.get_mut(&id).unwrap().state = GrantState::Applied;
    let row = runtime::LeaseRecord {
        id: lease_id.clone(),
        job: format!("Local\\polaris.job.{lease_id}"),
        owner_pid: 1,
        owner_birth: 1,
        owner_image: identity(3),
        profile: binding(10),
        grants: vec![id.clone()],
        armed: true,
        closed: false,
    };
    journal.leases.insert(lease_id.clone(), row.clone());
    journal.validate().unwrap();
    let mut bad = row.clone();
    bad.grants.push(id.clone());
    journal.leases.insert(lease_id.clone(), bad);
    assert!(journal.validate().is_err());
    let mut bad = row.clone();
    bad.profile.folder_identity = identity(9);
    journal.leases.insert(lease_id.clone(), bad);
    assert!(journal.validate().is_err());
    journal.leases.insert(lease_id.clone(), row.clone());
    journal.grants.get_mut(&id).unwrap().state = GrantState::Prepared;
    assert!(journal.validate().is_err());
    journal.leases.get_mut(&lease_id).unwrap().closed = true;
    journal.validate().unwrap();
    journal.leases.get_mut(&lease_id).unwrap().owner_birth = 0;
    assert!(journal.validate().is_err());
}

#[test]
fn windows_grant_unit_inspect_missing_state_creates_nothing() {
    let temp = fixture();
    let path = temp.path().join("absent");
    assert!(GrantJournal::inspect(&path).unwrap().is_empty());
    assert!(!path.exists());
    WindowsPrivateRoot::create_new(&path).unwrap();
    assert!(GrantJournal::inspect(&path).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
}

#[test]
fn windows_grant_unit_inspect_reads_committed_snapshot_without_taking_writer_lock() {
    let temp = fixture();
    let path = temp.path().join("state");
    WindowsPrivateRoot::create_new(&path).unwrap();
    let mut writer = GrantJournal::open_inner(&path).unwrap();
    writer.journal = journal_with(entry(&"a".repeat(32), 1, 10, descriptor()));
    writer.save().unwrap();
    let before = std::fs::read(path.join(FILE)).unwrap();
    assert!(GrantJournal::open_inner(&path).is_err());
    let rows = GrantJournal::inspect(&path).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].state, GrantState::Prepared);
    assert_eq!(std::fs::read(path.join(FILE)).unwrap(), before);
    std::fs::write(path.join(FILE), b"{}").unwrap();
    assert!(GrantJournal::inspect(&path).is_err());
}

#[test]
fn windows_grant_unit_admission_path_comparison_uses_component_boundaries() {
    let root = Path::new(r"\\?\D:\Host\State");
    assert!(path_contains(root, Path::new(r"\\?\d:\host\STATE\child")));
    assert!(path_contains(root, root));
    assert!(!path_contains(root, Path::new(r"\\?\D:\Host\States")));
    assert!(!path_contains(root, Path::new(r"\\?\E:\Host\State")));
}

#[test]
fn windows_grant_unit_admission_refuses_host_keys_state_and_image_for_all_grants() {
    let state = Path::new(r"\\?\D:\Users\User\.polaris\state");
    let home = Path::new(r"\\?\D:\Users\User");
    let exe = Path::new(r"\\?\D:\Host\bin\polaris.exe");
    for denied in [
        r"\\?\D:\Host",
        r"\\?\D:\Host\bin",
        r"\\?\D:\Users\User\.ssh",
        r"\\?\D:\Users\User\.SSH\keys",
        r"\\?\D:\Users\User",
        r"\\?\D:\Users\User\.polaris",
        r"\\?\D:\Users\User\.cargo",
    ] {
        assert!(
            admit_paths(Path::new(denied), state, home, exe).is_err(),
            "{denied}"
        );
    }
    for allowed in [
        r"\\?\D:\Project",
        r"\\?\D:\Host\helper",
        r"\\?\D:\Users\User\.cargo\bin",
        r"\\?\D:\Users\User\.ssh-backup",
    ] {
        admit_paths(Path::new(allowed), state, home, exe).unwrap();
    }
}

#[test]
fn windows_grant_unit_outer_job_refuses_before_state_or_lock_creation() {
    if !super::super::current_process_in_job().unwrap() {
        return;
    }
    let temp = fixture();
    let missing = temp.path().join("missing-state");
    assert!(
        matches!(GrantJournal::open(&missing),Err(SandboxError::NotEnforced(message)) if message.contains("outer job"))
    );
    assert!(!missing.exists());
    let state = temp.path().join("state");
    WindowsPrivateRoot::create_new(&state).unwrap();
    assert!(GrantJournal::open(&state).is_err());
    assert_eq!(std::fs::read_dir(state).unwrap().count(), 0);
}

fn sid(n: u32) -> Vec<u8> {
    let mut bytes = vec![1, 2, 0, 0, 0, 0, 0, 15];
    bytes.extend(2u32.to_le_bytes());
    bytes.extend(n.to_le_bytes());
    bytes
}
fn descriptor() -> acl::Descriptor {
    acl::Descriptor {
        owner: sid(1),
        group: sid(2),
        control: 0x1004,
        revision: 2,
        aces: vec![acl::allow(&sid(3), acl::MODIFY).unwrap()],
    }
}
fn identity(n: u8) -> WindowsFileIdentity {
    serde_json::from_value(
        serde_json::json!({"volume":1,"file_id":[n,n,n,n,n,n,n,n,n,n,n,n,n,n,n,n]}),
    )
    .unwrap()
}
fn binding(n: u32) -> ProfileBinding {
    ProfileBinding {
        name: format!("polaris.w.{}", "a".repeat(52)),
        mode: ProfileMode::WorkspaceWrite,
        root_digest: [0; 32],
        root_identity: identity(1),
        sid: acl::sid_text(&sid(n)).unwrap(),
        folder_identity: identity(2),
    }
}
fn entry(id: &str, sequence: u64, n: u32, before: acl::Descriptor) -> Entry {
    let delta = acl::allow(&sid(n), acl::MODIFY).unwrap();
    let after = before.add(&delta).unwrap();
    Entry {
        id: id.into(),
        sequence,
        root: key(identity(1)).unwrap(),
        profile: binding(n),
        sid: sid(n),
        right: Right::Modify,
        state: GrantState::Prepared,
        before_digest: before.digest().unwrap(),
        original_before: before.clone(),
        delta: Some(delta),
        transition_before: before,
        after_digest: after.digest().unwrap(),
    }
}
fn fixture() -> tempfile::TempDir {
    let root = std::env::var_os("POLARIS_WINDOWS_GRANT_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    tempfile::tempdir_in(root).unwrap()
}
fn journal_with(entry: Entry) -> Journal {
    let mut journal = Journal::empty();
    journal.roots.insert(
        entry.root.clone(),
        Root {
            path: PathBuf::from(r"\\?\D:\grant-fixture"),
            identity: identity(1),
            baseline: descriptor(),
        },
    );
    journal.grants.insert(entry.id.clone(), entry);
    journal
}

#[test]
fn windows_grant_unit_delta_preserves_deny_and_inherited_bytes() {
    let mut before = descriptor();
    let mut deny = acl::allow(&sid(7), acl::READ_EXECUTE).unwrap();
    deny[0] = 1;
    let mut inherited = acl::allow(&sid(8), acl::MODIFY).unwrap();
    inherited[1] |= 0x10;
    before.aces.insert(0, deny.clone());
    before.aces.push(inherited.clone());
    before.validate().unwrap();
    let delta = acl::allow(&sid(9), acl::READ_EXECUTE).unwrap();
    let after = before.add(&delta).unwrap();
    assert_eq!(after.aces[0], deny);
    assert_eq!(after.aces[1], before.aces[1]);
    assert_eq!(after.aces[2], delta);
    assert_eq!(after.aces[3], inherited);
    assert_eq!(after.owner, before.owner);
    assert_eq!(after.group, before.group);
    assert_eq!(after.control, before.control);
}
#[test]
fn windows_grant_unit_descriptor_refuses_null_malformed_and_noncanonical() {
    let mut value = descriptor();
    value.validate().unwrap();
    value.control = 0;
    assert!(value.validate().is_err());
    let mut value = descriptor();
    value.aces[0][2] = 1;
    assert!(value.validate().is_err());
    let mut value = descriptor();
    value.aces[0][0] = 9;
    assert!(value.validate().is_err());
    let mut value = descriptor();
    let mut deny = value.aces[0].clone();
    deny[0] = 1;
    value.aces.push(deny);
    assert!(value.validate().is_err());
    let mut value = descriptor();
    value.control |= 8;
    assert!(value.validate().is_err());
    assert_eq!(acl::sid_text(&sid(1234)).unwrap(), "S-1-15-2-1234");
    assert!(acl::sid_text(&[1, 1, 0]).is_err());
}
#[test]
fn windows_grant_unit_revocation_preserves_other_operation_in_creation_order() {
    let a = "f".repeat(32);
    let b = "a".repeat(32);
    let mut first = entry(&a, 1, 10, descriptor());
    first.state = GrantState::Applied;
    let mut journal = journal_with(first);
    let before = journal.expected(&key(identity(1)).unwrap(), None).unwrap();
    let mut second = entry(&b, 2, 11, before);
    second.state = GrantState::Applied;
    journal.grants.insert(b.clone(), second);
    journal.validate().unwrap();
    let both = journal.expected(&key(identity(1)).unwrap(), None).unwrap();
    assert_eq!(both.aces[1], acl::allow(&sid(10), acl::MODIFY).unwrap());
    assert_eq!(both.aces[2], acl::allow(&sid(11), acl::MODIFY).unwrap());
    let after = journal
        .expected(&key(identity(1)).unwrap(), Some(&a))
        .unwrap();
    let row = journal.grants.get_mut(&a).unwrap();
    row.state = GrantState::Revoking;
    row.transition_before = both;
    row.after_digest = after.digest().unwrap();
    journal.validate().unwrap();
    assert_eq!(journal.grants[&a].transition_after().unwrap(), after);
    journal.grants.get_mut(&a).unwrap().state = GrantState::Revoked;
    assert_eq!(
        journal.expected(&key(identity(1)).unwrap(), None).unwrap(),
        after
    );
    assert!(
        after
            .aces
            .contains(&acl::allow(&sid(11), acl::MODIFY).unwrap())
    );
}
#[test]
fn windows_grant_unit_foreign_sid_digest_and_unresolved_conflicts_refused() {
    let a = "a".repeat(32);
    let mut journal = journal_with(entry(&a, 1, 10, descriptor()));
    journal.validate().unwrap();
    journal.grants.get_mut(&a).unwrap().profile.sid = "S-1-15-2-999".into();
    assert!(journal.validate().is_err());
    journal.grants.get_mut(&a).unwrap().profile = binding(10);
    journal.grants.get_mut(&a).unwrap().after_digest[31] ^= 1;
    assert!(journal.validate().is_err());
    let mut journal = journal_with(entry(&a, 1, 10, descriptor()));
    let b = "b".repeat(32);
    journal
        .grants
        .insert(b.clone(), entry(&b, 2, 11, descriptor()));
    assert!(journal.validate().is_err());
}
#[test]
fn windows_grant_unit_existing_ace_is_not_owned_and_is_not_removed() {
    let a = "a".repeat(32);
    let mut row = entry(&a, 1, 3, descriptor());
    row.delta = None;
    row.after_digest = row.transition_before.digest().unwrap();
    let mut journal = journal_with(row);
    journal.validate().unwrap();
    journal.grants.get_mut(&a).unwrap().state = GrantState::Applied;
    assert_eq!(
        journal.expected(&key(identity(1)).unwrap(), None).unwrap(),
        descriptor()
    );
    let row = journal.grants.get_mut(&a).unwrap();
    row.state = GrantState::Revoking;
    assert_eq!(row.transition_after().unwrap(), descriptor());
    assert!(descriptor().has_excess(&sid(3), acl::READ_EXECUTE));
}
#[test]
fn windows_grant_unit_native_security_handle_is_pinned_and_read_only_observation() {
    let temp = fixture();
    let path = temp.path().join("root");
    std::fs::create_dir(&path).unwrap();
    let pin = WindowsPinnedDirectory::open_existing(&path).unwrap();
    let handle = pin.open_security().unwrap();
    assert_eq!(handle.identity(), pin.identity());
    let before = acl::read(&handle).unwrap();
    before.validate().unwrap();
    assert!(std::fs::rename(&path, temp.path().join("moved")).is_err());
    assert!(acl::read(&handle).unwrap() == before);
    handle.revalidate().unwrap();
    assert!(WindowsPinnedDirectory::open_existing(&path.with_file_name("root.")).is_err());
}
#[test]
fn windows_grant_unit_private_journal_restart_exclusive_and_stale_refusal() {
    let temp = fixture();
    let path = temp.path().join("state");
    WindowsPrivateRoot::create_new(&path).unwrap();
    let mut store = GrantJournal::open_inner(&path).unwrap();
    assert!(store.list().unwrap().is_empty());
    assert!(GrantJournal::open_inner(&path).is_err());
    let a = "a".repeat(32);
    store.journal = journal_with(entry(&a, 1, 10, descriptor()));
    store.save().unwrap();
    let snapshot = store.snapshot.clone();
    drop(store);
    let mut store = GrantJournal::open_inner(&path).unwrap();
    assert_eq!(store.snapshot, snapshot);
    assert_eq!(store.list().unwrap()[0].state, GrantState::Prepared);
    let corrupt = b"{\"schema_version\":99}";
    std::fs::write(path.join(FILE), corrupt).unwrap();
    assert!(store.save().is_err());
    assert_eq!(std::fs::read(path.join(FILE)).unwrap(), corrupt);
}
#[test]
fn windows_grant_unit_d8_refuses_dacl_write_without_changes() {
    if !super::super::current_process_in_job().unwrap() {
        return;
    }
    let temp = fixture();
    let path = temp.path().join("root");
    std::fs::create_dir(&path).unwrap();
    let pin = WindowsPinnedDirectory::open_existing(&path).unwrap();
    let handle = pin.open_security().unwrap();
    let before = acl::read(&handle).unwrap();
    let after = before
        .add(&acl::allow(&sid(1234), acl::READ_EXECUTE).unwrap())
        .unwrap();
    assert!(acl::write(&handle, &before, &after).is_err());
    assert!(acl::read(&handle).unwrap() == before);
}
