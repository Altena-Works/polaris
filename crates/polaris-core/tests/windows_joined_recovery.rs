//! Real entry/lease tests of metadata-only joined recovery; no source apply runs.
#![cfg(windows)]
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    apply_intent::*, management_effect::*, project_mutation::ProjectMutationOwnerV1,
};
use serde::Serialize;
use std::{
    fs,
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
type Hash = ManagementEffectHashV1;
fn wire(name: &str) -> Vec<u8> {
    fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/apply-intent-v1-capacity-positive")
            .join(name),
    )
    .unwrap()
}
#[derive(Serialize)]
struct Unsigned<'a> {
    version: u32,
    sequence: u64,
    previous_hash: Hash,
    event: &'a ManagementEffectEventV1,
}
#[derive(Serialize)]
struct Envelope<'a> {
    version: u32,
    sequence: u64,
    previous_hash: Hash,
    event: &'a ManagementEffectEventV1,
    event_hash: Hash,
}
fn rows(events: &[ManagementEffectEventV1]) -> (Vec<u8>, Vec<Hash>) {
    let mut previous_hash = Hash::from_hex(&"0".repeat(64)).unwrap();
    let mut bytes = Vec::new();
    let mut hashes = Vec::new();
    for (index, event) in events.iter().enumerate() {
        let sequence = index as u64 + 1;
        let event_hash = Hash::digest(
            &serde_json::to_vec(&Unsigned {
                version: 1,
                sequence,
                previous_hash,
                event,
            })
            .unwrap(),
        );
        bytes.extend(
            serde_json::to_vec(&Envelope {
                version: 1,
                sequence,
                previous_hash,
                event,
                event_hash,
            })
            .unwrap(),
        );
        bytes.push(b'\n');
        hashes.push(event_hash);
        previous_hash = event_hash;
    }
    (bytes, hashes)
}
fn put(directory: &WindowsFamilyDirectory, name: &str, body: &[u8], create: bool) {
    let mut file = directory.open_file(name.as_ref(), true, create).unwrap();
    file.set_len(0).unwrap();
    file.write_all(body).unwrap();
    file.sync_all().unwrap();
}
fn setup(
    project: &Path,
    state: &Path,
    lease: &polaris_core::project_mutation::ProjectMutationLeaseV1,
    rescue: bool,
    mismatch: bool,
) -> (Vec<u8>, PathBuf) {
    let mut zero =
        ApplyIntentEnvelopeV1::from_canonical_bytes(&wire("generation-00.v1.json")).unwrap();
    let descriptor = zero.descriptor.as_mut().unwrap();
    descriptor.project_binding = Hash::digest(
        project
            .canonicalize()
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    );
    descriptor.operation_key = c12_operation_key(
        descriptor.project_binding,
        descriptor.management_operation_id,
    )
    .unwrap();
    if let ApplyContextV1::Participation { mutation_id, .. } = &mut descriptor.context {
        *mutation_id = descriptor.operation_key;
    }
    descriptor.recovery_child = recovery_child(descriptor.operation_key).unwrap();
    let key = descriptor.operation_key.as_hex();
    let descriptor_hash = descriptor.descriptor_hash().unwrap();
    zero.descriptor_hash = descriptor_hash;
    zero.generation.descriptor_hash = descriptor_hash;
    zero.record_hash = zero.generation.record_hash().unwrap();
    zero.canonical_bytes().unwrap();
    let mut request: PrepareManagementEffectV1 =
        serde_json::from_slice(&wire("prepare-management.v1.json")).unwrap();
    request.scope.project = zero.descriptor.as_ref().unwrap().project_binding;
    request.request_hash = descriptor_hash;
    // The frozen encoder vector predates the owner's irreversible-local contract.
    request.rewind = ManagementRewindDispositionV1::IrreversibleLocal;
    // Ordinary prepare must remain closed even though recovery can inspect history.
    let ordinary = ManagementEffectStoreV1::open(project, lease).unwrap();
    let before = fs::read(state.join("management-effects-v1/journal.v1.jsonl")).unwrap();
    assert!(
        matches!(ordinary.prepare(lease, ordinary.cursor().unwrap(), request.clone()),
        Err(ManagementEffectStoreError::Io(error)) if error.kind() == std::io::ErrorKind::Unsupported)
    );
    assert_eq!(
        fs::read(state.join("management-effects-v1/journal.v1.jsonl")).unwrap(),
        before
    );
    drop(ordinary);
    let mut events = Vec::new();
    if rescue {
        let prior = PrepareManagementEffectV1 {
            operation_id: "00000000000000000000000000000099".parse().unwrap(),
            inventory: ManagementInventoryIdV1::parse("C12").unwrap(),
            request_hash: Hash::digest(b"prior"),
            scope: ManagementEffectScopeV1 {
                project: request.scope.project,
                session: None,
                generation: 1,
                revision: 1,
                permission: ManagementPermissionScopeV1::Project,
                account_binding: None,
            },
            rewind: ManagementRewindDispositionV1::IrreversibleLocal,
        };
        let operation_id = prior.operation_id;
        events.push(ManagementEffectEventV1::Prepared { request: prior });
        events.push(ManagementEffectEventV1::Denied {
            operation_id,
            reason: ManagementDenialReasonV1::UserDeclined,
        });
    }
    events.push(ManagementEffectEventV1::Prepared {
        request: request.clone(),
    });
    events.push(ManagementEffectEventV1::EffectStarted {
        operation_id: request.operation_id,
    });
    let (journal, hashes) = rows(&events);
    let generation = ApplyGenerationV1 {
        schema_version: 1,
        sequence: 1,
        previous_record_hash: zero.record_hash,
        descriptor_hash,
        phase: ApplyPhaseV1::RecoveryPrepared,
        evidence: ApplyEvidenceV1::RecoveryPrepared {
            child_identity: IdentityV1 {
                device: 1,
                inode: 2,
            },
            journal_header_hash: Hash::digest(b"retained source header"),
            journal_header_bytes: 1,
            directory_synced: true,
            generic_prepared_generation: 0,
            generic_prepared_hash: hashes[events.len() - 2],
            generic_prepared_sequence: events.len() as u64 - 1,
        },
    };
    let one = ApplyIntentEnvelopeV1 {
        schema_version: 1,
        descriptor: None,
        descriptor_hash,
        record_hash: generation.record_hash().unwrap(),
        generation,
    };
    let generation = ApplyGenerationV1 {
        schema_version: 1,
        sequence: 2,
        previous_record_hash: one.record_hash,
        descriptor_hash,
        phase: ApplyPhaseV1::EffectStarted,
        evidence: ApplyEvidenceV1::EffectStarted {
            generic_generation: 0,
            generic_event_hash: if mismatch {
                Hash::digest(b"unjoined event")
            } else {
                hashes[events.len() - 1]
            },
            generic_sequence: events.len() as u64,
        },
    };
    let two = ApplyIntentEnvelopeV1 {
        schema_version: 1,
        descriptor: None,
        descriptor_hash,
        record_hash: generation.record_hash().unwrap(),
        generation,
    };
    let state_pin = WindowsFamilyDirectory::open_existing(state).unwrap();
    let root = state_pin.child("apply-intents-v1".as_ref(), true).unwrap();
    for name in ["active", "archive", "staging"] {
        root.child(name.as_ref(), true).unwrap();
    }
    let leaf = root
        .child("active".as_ref(), false)
        .unwrap()
        .child(key.as_ref(), true)
        .unwrap();
    for (name, body) in [
        ("request.v1.json", wire("request.v1.json")),
        ("source-before.v1.json", wire("source-before.v1.json")),
        ("g00.v1.json", zero.canonical_bytes().unwrap()),
        ("g01.v1.json", one.canonical_bytes().unwrap()),
        ("g02.v1.json", two.canonical_bytes().unwrap()),
    ] {
        put(&leaf, name, &body, true);
    }
    leaf.sync_all().unwrap();
    let management = state_pin
        .child("management-effects-v1".as_ref(), false)
        .unwrap();
    put(&management, "journal.v1.jsonl", &journal, false);
    management.sync_all().unwrap();
    (journal, state.join("apply-intents-v1/active").join(key))
}
fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    let project = fixture.join("project");
    let owner = ProjectMutationOwnerV1::for_project(&project).unwrap();
    let lease = owner.try_mutation().unwrap();
    let state = lease.store_root().parent().unwrap();
    let mut limits = ManagementEffectLimitsV1::default();
    if mode == "seal" {
        limits.max_records = 4;
    }
    if mode == "empty" || mode == "staging" {
        if mode == "staging" {
            let root = WindowsFamilyDirectory::open_existing(state)
                .unwrap()
                .child("apply-intents-v1".as_ref(), true)
                .unwrap();
            for n in ["active", "archive", "staging"] {
                root.child(n.as_ref(), true).unwrap();
            }
            root.child("staging".as_ref(), false)
                .unwrap()
                .child("pending".as_ref(), true)
                .unwrap();
            assert!(
                JoinedManagementEffectRecoveryV1::inspect_windows_at_state_dir(
                    &project, state, &lease, limits
                )
                .is_err()
            );
        } else {
            assert!(
                JoinedManagementEffectRecoveryV1::inspect_windows_at_state_dir(
                    &project, state, &lease, limits
                )
                .unwrap()
                .is_none()
            );
            assert!(!state.join("apply-intents-v1").exists());
        }
        assert!(!state.join("management-effects-v1").exists());
        return;
    }
    let journal = state.join("management-effects-v1/journal.v1.jsonl");
    let receipt = fixture.join("prefix.bin");
    let intent_leaf = if phase == "write" {
        let (prefix, leaf) = setup(&project, state, &lease, mode == "seal", mode == "mismatch");
        fs::write(&receipt, &prefix).unwrap();
        fs::write(fixture.join("leaf.txt"), leaf.to_str().unwrap()).unwrap();
        if ["torn", "mismatch", "stale"].contains(&mode) {
            let mut torn = prefix;
            torn.extend_from_slice(b"{torn");
            fs::write(&journal, torn).unwrap();
        }
        if mode == "restart" {
            println!("joined fixture durable before exit");
            std::io::stdout().flush().unwrap();
            std::process::exit(37);
        }
        leaf
    } else {
        PathBuf::from(fs::read_to_string(fixture.join("leaf.txt")).unwrap())
    };
    let before = fs::read(&journal).unwrap();
    if mode == "wrong_project" {
        let other = fixture.join("other-project");
        fs::create_dir_all(other.join(".git")).unwrap();
        let other_owner = ProjectMutationOwnerV1::for_project(&other).unwrap();
        let wrong = other_owner.try_mutation().unwrap();
        assert!(
            JoinedManagementEffectRecoveryV1::inspect_windows_at_state_dir(
                &project, state, &wrong, limits
            )
            .is_err()
        );
        assert_eq!(fs::read(journal).unwrap(), before);
        return;
    }
    if mode == "mismatch" {
        assert!(
            JoinedManagementEffectRecoveryV1::inspect_windows_at_state_dir(
                &project, state, &lease, limits
            )
            .is_err()
        );
        assert_eq!(fs::read(journal).unwrap(), before);
        return;
    }
    let token = JoinedManagementEffectRecoveryV1::inspect_windows_at_state_dir(
        &project, state, &lease, limits,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        fs::read(&journal).unwrap(),
        before,
        "inspection must not repair a torn tail"
    );
    if mode == "stale" {
        fs::write(intent_leaf.join("g02.v1.json"), b"{changed").unwrap();
        assert!(token.recover_windows(&lease).is_err());
        assert_eq!(fs::read(journal).unwrap(), before);
        return;
    }
    let event = token.recover_windows(&lease).unwrap();
    assert!(matches!(
        event.event,
        ManagementEffectEventV1::OutcomeUnknown {
            reason: ManagementUnknownReasonV1::ProcessRestart,
            ..
        }
    ));
    let prefix = fs::read(receipt).unwrap();
    assert!(fs::read(&journal).unwrap().starts_with(&prefix));
    if mode == "seal" {
        assert!(state.join("management-effects-v1/CURRENT").exists());
        assert_eq!(event.evidence.generation, 1);
    }
    let active_journal = if mode == "seal" {
        state.join("management-effects-v1/generations/1/journal.v1.jsonl")
    } else {
        journal.clone()
    };
    let after = fs::read(&active_journal).unwrap();
    let repeated = JoinedManagementEffectRecoveryV1::inspect_windows_at_state_dir(
        &project, state, &lease, limits,
    )
    .unwrap()
    .unwrap()
    .recover_windows(&lease)
    .unwrap();
    assert_eq!(repeated, event);
    assert_eq!(
        fs::read(&active_journal).unwrap(),
        after,
        "no repeated unknown or dispatch"
    );
    assert!(ManagementEffectStoreV1::open(&project, &lease).is_err());
    assert_eq!(
        fs::read(active_journal).unwrap(),
        after,
        "ordinary opener must not repair historical C12"
    );
}
fn run(name: &str, mode: &str) {
    const CHILD: &str = "POLARIS_M3_JOINED_CHILD";
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os(CHILD).is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_M3_JOINED_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_M3_JOINED_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("m3-production-joined-")
        .tempdir_in(base)
        .unwrap()
        .keep();
    fs::create_dir_all(fixture.join("project/.git")).unwrap();
    for phase in if mode == "restart" {
        vec!["write", "read"]
    } else {
        vec!["write"]
    } {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env(CHILD, mode)
            .env("POLARIS_M3_JOINED_FIXTURE", &fixture)
            .env("POLARIS_M3_JOINED_PHASE", phase)
            .env("POLARIS_DATA_DIR", fixture.join("data"))
            .env("HOME", fixture.join("forged-home"))
            .env("USERPROFILE", fixture.join("forged-profile"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        if mode == "restart" && phase == "write" {
            assert_eq!(
                output.status.code(),
                Some(37),
                "{stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(stdout.contains("joined fixture durable before exit"));
        } else {
            assert!(
                output.status.success()
                    && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
                "{mode}/{phase}: {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}
macro_rules! case {
    ($name:ident,$mode:literal) => {
        #[test]
        fn $name() {
            run(stringify!($name), $mode);
        }
    };
}
case!(windows_joined_production_abrupt_restart, "restart");
case!(windows_joined_production_torn_tail, "torn");
case!(windows_joined_production_generation_rescue, "seal");
case!(
    windows_joined_production_join_mismatch_preserves_torn_tail,
    "mismatch"
);
case!(
    windows_joined_production_wrong_project_preserves_bytes,
    "wrong_project"
);
case!(
    windows_joined_production_changed_intent_refuses_before_repair,
    "stale"
);
case!(windows_joined_production_absence_never_creates, "empty");
case!(
    windows_joined_production_staging_refuses_before_create,
    "staging"
);
