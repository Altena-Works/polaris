//! Grant journal units: exact deltas, the auto-inherit latch, revoke and private storage.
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
            auto_inherited: false,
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

// SE_DACL_AUTO_INHERITED amendment (spec 2026-11-14): SetSecurityInfo sets
// 0x0400 on a protected explicit-ACE root (observed 0x1004 -> 0x1404).
#[test]
fn windows_grant_unit_landed_admits_only_a_newly_set_auto_inherited_bit() {
    let recorded = descriptor();
    assert!(acl::landed(&recorded, &recorded));
    assert_eq!(recorded.latched().control, 0x1404);
    assert!(acl::landed(&recorded, &recorded.latched()));
    // 1 -> 0 is drift.
    assert!(!acl::landed(&recorded.latched(), &recorded));
    let mut unprotected = recorded.latched();
    unprotected.control &= !0x1000;
    assert!(!acl::landed(&recorded, &unprotected));
    let mut request = recorded.latched();
    request.control |= 0x0100;
    assert!(!acl::landed(&recorded, &request));
    let extra = recorded
        .latched()
        .add(&acl::allow(&sid(4), acl::READ_EXECUTE).unwrap())
        .unwrap();
    assert!(!acl::landed(&recorded, &extra));
    let mut fewer = recorded.latched();
    fewer.aces.clear();
    assert!(!acl::landed(&recorded, &fewer));
    let mut owner = recorded.latched();
    owner.owner = sid(9);
    assert!(!acl::landed(&recorded, &owner));
    let ordered = recorded
        .add(&acl::allow(&sid(4), acl::READ_EXECUTE).unwrap())
        .unwrap();
    let mut reordered = ordered.latched();
    reordered.aces.swap(0, 1);
    assert!(!acl::landed(&ordered, &reordered));
}
#[test]
fn windows_grant_unit_only_protected_explicit_roots_are_admissible() {
    let mut three = descriptor();
    three
        .aces
        .push(acl::allow(&sid(4), acl::READ_EXECUTE).unwrap());
    three
        .aces
        .push(acl::allow(&sid(5), acl::READ_EXECUTE).unwrap());
    three.validate().unwrap();
    assert!(three.admissible());
    assert!(three.latched().admissible());
    let mut unprotected = three.clone();
    unprotected.control = 0x0404;
    assert!(!unprotected.admissible());
    let mut request = three.clone();
    request.control = 0x1104;
    assert!(!request.admissible());
    let mut inherited = three.clone();
    let mut ace = acl::allow(&sid(6), acl::MODIFY).unwrap();
    ace[1] |= 0x10;
    inherited.aces.push(ace);
    inherited.validate().unwrap();
    assert!(!inherited.admissible());
}
#[test]
fn windows_grant_unit_recovery_accepts_recorded_sides_and_their_latched_forms_only() {
    let row = entry(&"a".repeat(32), 1, 10, descriptor());
    let before = descriptor();
    let after = row.transition_after().unwrap();
    assert_eq!(row.recovery_target(&before, false).unwrap(), after);
    assert_eq!(row.recovery_target(&after, false).unwrap(), after);
    // The target keeps the observed control so the equal-control write
    // precondition holds when an interrupted write already set the bit.
    assert_eq!(
        row.recovery_target(&before.latched(), false).unwrap(),
        after.latched()
    );
    assert_eq!(
        row.recovery_target(&after.latched(), false).unwrap(),
        after.latched()
    );
    // Once the root has latched, the bit can no longer be newly set.
    assert!(row.recovery_target(&before.latched(), true).is_err());
    // A transition without an owned delta never writes, so it cannot latch.
    let mut unowned = row.clone();
    unowned.delta = None;
    assert_eq!(unowned.recovery_target(&before, false).unwrap(), before);
    assert!(unowned.recovery_target(&before.latched(), false).is_err());
    let extra = after
        .add(&acl::allow(&sid(11), acl::MODIFY).unwrap())
        .unwrap();
    assert!(row.recovery_target(&extra.latched(), false).is_err());
    // Recorded after the latch: a 1 -> 0 observation is drift.
    let mut later = row.clone();
    later.transition_before = before.latched();
    assert!(later.recovery_target(&before, false).is_err());
    // An interrupted revoke recorded before the latch.
    let mut revoking = row.clone();
    revoking.state = GrantState::Revoking;
    revoking.transition_before = after.clone();
    assert_eq!(
        revoking.recovery_target(&before.latched(), false).unwrap(),
        before.latched()
    );
}
#[test]
fn windows_grant_unit_prepared_landed_with_auto_inherited_is_revoked_without_applied() {
    let a = "a".repeat(32);
    let root = key(identity(1)).unwrap();
    let journal = journal_with(entry(&a, 1, 10, descriptor()));
    journal.validate().unwrap();
    // The 11/14 d3 state: Prepared, ACE applied by the OS, bit newly set.
    let landed = journal.grants[&a].transition_after().unwrap().latched();
    let next = journal.revoking(&a, &landed).unwrap();
    assert_eq!(next.grants[&a].state, GrantState::Revoking);
    assert_eq!(next.grants[&a].transition_before, landed);
    assert!(next.roots[&root].auto_inherited);
    assert_eq!(
        next.grants[&a].transition_after().unwrap(),
        descriptor().latched()
    );
    assert_eq!(journal.grants[&a].state, GrantState::Prepared);
    let done = next.settle(&a, &descriptor().latched()).unwrap();
    assert_eq!(done.grants[&a].state, GrantState::Revoked);
    assert_eq!(done.expected(&root, None).unwrap(), descriptor().latched());
    // Prepared whose ACE never landed but whose root gained the bit.
    let next = journal.revoking(&a, &descriptor().latched()).unwrap();
    assert!(next.roots[&root].auto_inherited);
    assert_eq!(next.grants[&a].transition_before, landed);
    // An unrelated extra ACE stays refused.
    let extra = landed
        .add(&acl::allow(&sid(12), acl::MODIFY).unwrap())
        .unwrap();
    assert!(journal.revoking(&a, &extra).is_err());
    // An Applied grant whose root gained the bit outside a transition is drift.
    let mut applied = journal_with(entry(&a, 1, 10, descriptor()));
    applied.grants.get_mut(&a).unwrap().state = GrantState::Applied;
    applied.validate().unwrap();
    let outside = applied.expected(&root, None).unwrap().latched();
    assert!(applied.revoking(&a, &outside).is_err());
}
#[test]
fn windows_grant_unit_settle_latches_and_unlatched_records_are_unchanged() {
    let a = "a".repeat(32);
    let root = key(identity(1)).unwrap();
    let journal = journal_with(entry(&a, 1, 10, descriptor()));
    // Records that never latched serialize exactly as before and still parse.
    let bytes = serde_json::to_vec(&journal).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("auto_inherited"));
    let back: Journal = serde_json::from_slice(&bytes).unwrap();
    back.validate().unwrap();
    let after = journal.grants[&a].transition_after().unwrap();
    let exact = journal.settle(&a, &after).unwrap();
    assert_eq!(exact.grants[&a].state, GrantState::Applied);
    assert!(!exact.roots[&root].auto_inherited);
    let applied = journal.settle(&a, &after.latched()).unwrap();
    assert!(applied.roots[&root].auto_inherited);
    assert_eq!(applied.expected(&root, None).unwrap().control, 0x1404);
    // Entry digests keep the requested values; the root carries the latch.
    assert_eq!(applied.grants[&a].transition_before, descriptor());
    assert!(
        String::from_utf8_lossy(&serde_json::to_vec(&applied).unwrap())
            .contains("\"auto_inherited\":true")
    );
    // Not published: an unrelated difference, a lost bit, or no pending state.
    let extra = after
        .latched()
        .add(&acl::allow(&sid(12), acl::MODIFY).unwrap())
        .unwrap();
    assert!(journal.settle(&a, &extra).is_err());
    let revoking = applied.revoking(&a, &after.latched()).unwrap();
    assert!(revoking.settle(&a, &descriptor()).is_err());
    assert!(applied.settle(&a, &after.latched()).is_err());
    // The latch is only valid on a baseline without the bit and with an owned delta.
    let mut wrong = applied.clone();
    wrong.roots.get_mut(&root).unwrap().baseline = descriptor().latched();
    assert!(wrong.validate().is_err());
    let mut unowned = entry(&a, 1, 3, descriptor());
    unowned.delta = None;
    unowned.after_digest = unowned.transition_before.digest().unwrap();
    let mut wrong = journal_with(unowned);
    wrong.validate().unwrap();
    wrong.roots.get_mut(&root).unwrap().auto_inherited = true;
    assert!(wrong.validate().is_err());
}
#[test]
fn windows_grant_unit_baseline_with_auto_inherited_never_latches_and_unowned_rows_refuse() {
    let a = "a".repeat(32);
    let root = key(identity(1)).unwrap();
    // A root whose baseline already carries the bit: everything stays exact
    // and the latch is never recorded.
    let base = descriptor().latched();
    let mut journal = journal_with(entry(&a, 1, 10, base.clone()));
    journal.roots.get_mut(&root).unwrap().baseline = base.clone();
    journal.validate().unwrap();
    let after = journal.grants[&a].transition_after().unwrap();
    assert_eq!(after.control, 0x1404);
    let applied = journal.settle(&a, &after).unwrap();
    assert!(!applied.roots[&root].auto_inherited);
    applied.validate().unwrap();
    let revoking = applied.revoking(&a, &after).unwrap();
    assert!(!revoking.roots[&root].auto_inherited);
    let revoked = revoking.settle(&a, &base).unwrap();
    assert_eq!(revoked.grants[&a].state, GrantState::Revoked);
    assert!(!revoked.roots[&root].auto_inherited);
    assert_eq!(revoked.expected(&root, None).unwrap(), base);
    // An unowned (delta-free) Prepared row never writes, so observing its
    // recorded side with only the bit set is drift, not a landed write.
    let mut unowned = entry(&a, 1, 3, descriptor());
    unowned.delta = None;
    unowned.after_digest = unowned.transition_before.digest().unwrap();
    let journal = journal_with(unowned);
    journal.validate().unwrap();
    assert!(journal.revoking(&a, &descriptor().latched()).is_err());
    assert!(journal.revoking(&a, &descriptor()).is_ok());
}
