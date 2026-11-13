//! Windows startup ordering with real entry, EX/SH leases and cold restarts.
#![cfg(windows)]
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    apply_intent::*,
    conversation_state::{ConversationSnapshot, HistoryMode, SavedWorkflowConfigV1},
    management_effect::{startup::WindowsManagementStartupV1, *},
    project,
    project_mutation::ProjectMutationOwnerV1,
    session_store::PersistedSession,
    sync::composite::C10CompositeBlockerV1,
    workflow::{Phase, SessionWorkflow, WorkflowConfig, WorkflowMode},
};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
const SESSION: &str = "55555555-5555-4555-8555-555555555555";
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            let key = path.strip_prefix(root).unwrap().into();
            if path.is_dir() {
                out.insert(key, None);
                walk(root, &path, out);
            } else {
                out.insert(
                    key,
                    Some(if fs::metadata(&path).unwrap().len() == 0 {
                        vec![]
                    } else {
                        fs::read(&path).unwrap()
                    }),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
fn wire(name: &str) -> Vec<u8> {
    fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/apply-intent-v1-capacity-positive")
            .join(name),
    )
    .unwrap()
}
fn put(root: &WindowsFamilyDirectory, name: &str, body: &[u8]) {
    let mut file = root.open_file(name.as_ref(), true, true).unwrap();
    file.write_all(body).unwrap();
    file.sync_all().unwrap();
    root.sync_all().unwrap();
}
fn intent_root(state: &Path) -> WindowsFamilyDirectory {
    let state = WindowsFamilyDirectory::open_existing(state).unwrap();
    let root = state.child("apply-intents-v1".as_ref(), true).unwrap();
    for name in ["active", "archive", "staging"] {
        root.child(name.as_ref(), true).unwrap();
    }
    root
}
fn archive(state: &Path) -> PathBuf {
    let root = intent_root(state);
    let zero = ApplyIntentEnvelopeV1::from_canonical_bytes(&wire("generation-00.v1.json")).unwrap();
    let descriptor = zero.descriptor.as_ref().unwrap();
    let key = descriptor.operation_key.as_hex();
    let evidence: ApplyEvidenceV1 = serde_json::from_slice(
        &fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/apply-intent-v1-abandoned-all-null.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let generation = ApplyGenerationV1 {
        schema_version: 1,
        sequence: 1,
        previous_record_hash: zero.record_hash,
        descriptor_hash: zero.descriptor_hash,
        phase: ApplyPhaseV1::AbandonedBeforeEffect,
        evidence,
    };
    generation.verify_successor(&zero.generation).unwrap();
    let one = ApplyIntentEnvelopeV1 {
        schema_version: 1,
        descriptor: None,
        descriptor_hash: zero.descriptor_hash,
        record_hash: generation.record_hash().unwrap(),
        generation,
    };
    let seal = ArchiveSealV1 {
        schema_version: 1,
        operation_key: descriptor.operation_key,
        descriptor_hash: zero.descriptor_hash,
        terminal_sequence: 1,
        terminal_record_hash: one.record_hash,
        terminal_phase: ApplyPhaseV1::AbandonedBeforeEffect,
        request_hash: descriptor.workspace_apply_request_digest,
        source_before_hash: descriptor.source_before_observation_digest,
        journal_header_hash: None,
        journal_tip_hash: None,
        report_hash: None,
        marker_kind: None,
        marker_hash: None,
        generic_terminal_generation: None,
        generic_terminal_hash: None,
        generic_terminal_sequence: None,
        final_readback_hash: None,
    };
    seal.verify_terminal(descriptor, &one.generation).unwrap();
    let leaf = root
        .child("archive".as_ref(), false)
        .unwrap()
        .child(key.as_ref(), true)
        .unwrap();
    for (name, bytes) in [
        ("request.v1.json", wire("request.v1.json")),
        ("source-before.v1.json", wire("source-before.v1.json")),
        ("g00.v1.json", zero.canonical_bytes().unwrap()),
        ("g01.v1.json", one.canonical_bytes().unwrap()),
        ("archive-seal.v1.json", seal.canonical_bytes().unwrap()),
    ] {
        put(&leaf, name, &bytes);
    }
    state.join("apply-intents-v1").join("archive").join(key)
}
fn exact(actual: &ConversationSnapshot, expected: &ConversationSnapshot) {
    assert_eq!(actual.state, expected.state);
    assert_eq!(actual.raw_hash, expected.raw_hash);
    assert_eq!(actual.raw_offset, expected.raw_offset);
}
fn exit_saved(fixture: &Path, session: &PersistedSession, op: ManagementOperationIdV1) -> ! {
    fs::write(
        fixture.join("expected.json"),
        serde_json::to_vec(
            &serde_json::json!({"snapshot":session.snapshot().unwrap(),"operation":op}),
        )
        .unwrap(),
    )
    .unwrap();
    println!("startup fixture durable before exit");
    std::io::stdout().flush().unwrap();
    std::process::exit(37)
}
fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let root = fixture.join("project").canonicalize().unwrap();
    let data = fixture.join("data");
    if mode == "entry" {
        let before = tree(fixture);
        assert!(project::state_dir(&root).is_err());
        assert_eq!(tree(fixture), before);
        return;
    }
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    if mode == "loose" {
        fs::create_dir(&data).unwrap();
        let before = tree(fixture);
        assert!(project::state_dir(&root).is_err());
        assert_eq!(tree(fixture), before);
        assert!(WindowsPrivateRoot::open_existing(&data).is_err());
        return;
    }
    let state = project::state_dir(&root).unwrap();
    let database = state.join("memory.sqlite3");
    let owner = ProjectMutationOwnerV1::for_project(&root).unwrap();
    let lease = owner.try_mutation().unwrap();
    if phase == "read" {
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.join("expected.json")).unwrap()).unwrap();
        let expected: ConversationSnapshot =
            serde_json::from_value(saved["snapshot"].clone()).unwrap();
        let op: ManagementOperationIdV1 =
            serde_json::from_value(saved["operation"].clone()).unwrap();
        let session =
            PersistedSession::open(&data, &database, root.to_str().unwrap(), SESSION).unwrap();
        exact(&session.snapshot().unwrap(), &expected);
        let source = tree(session.store.directory());
        let startup = WindowsManagementStartupV1::recover(&root, &state, &lease).unwrap();
        if mode == "corrupt" {
            assert!(startup.workflow_recovery_issue.is_some());
            assert!(startup.blocker.is_some());
            assert!(matches!(
                startup.effects.effect(op).unwrap().unwrap().state,
                ManagementEffectStateV1::OutcomeUnknown { .. }
            ));
        } else {
            assert!(startup.workflow_recovery_issue.is_none());
            assert!(startup.blocker.is_none());
            let effect = startup.effects.effect(op).unwrap().unwrap();
            match mode {
                "prepared" => assert!(matches!(
                    effect.state,
                    ManagementEffectStateV1::Denied { .. }
                )),
                "before" => assert!(matches!(
                    effect.state,
                    ManagementEffectStateV1::ReconciledAbandon { .. }
                )),
                _ => assert!(matches!(
                    effect.state,
                    ManagementEffectStateV1::Completed { .. }
                )),
            }
        }
        exact(&session.snapshot().unwrap(), &expected);
        assert_eq!(tree(session.store.directory()), source);
        drop(startup);
        let before = tree(fixture);
        let again = WindowsManagementStartupV1::recover(&root, &state, &lease).unwrap();
        assert_eq!(again.blocker.is_some(), mode == "corrupt");
        assert_eq!(tree(fixture), before);
        return;
    }
    if mode == "bootstrap" {
        assert_eq!(state, data.join("state").join(project::project_id(&root)));
        let pins = [
            data.clone(),
            data.join("state"),
            state.clone(),
            state.join("rewind-workspace"),
        ]
        .map(|p| WindowsPrivateRoot::open_existing(&p).unwrap());
        let before = tree(fixture);
        assert_eq!(project::state_dir(&root).unwrap(), state);
        assert_eq!(tree(fixture), before);
        for pin in pins {
            pin.revalidate().unwrap();
        }
        assert!(!fixture.join("forged-home").exists());
        assert!(!fixture.join("forged-profile").exists());
        return;
    }
    if matches!(
        mode,
        "idle" | "empty" | "archive" | "bad_archive" | "partial" | "active" | "staging" | "foreign"
    ) {
        if mode == "empty" {
            intent_root(&state);
        }
        if matches!(mode, "archive" | "bad_archive") {
            let leaf = archive(&state);
            if mode == "bad_archive" {
                let pin = WindowsFamilyDirectory::open_existing(&leaf).unwrap();
                let mut f = pin.open_file("g01.v1.json".as_ref(), true, false).unwrap();
                f.write_all(b"{}").unwrap();
                f.sync_all().unwrap();
            }
        }
        if matches!(mode, "active" | "staging") {
            let root = intent_root(&state);
            root.child(mode.as_ref(), false)
                .unwrap()
                .child("retained".as_ref(), true)
                .unwrap();
        }
        if mode == "partial" {
            let pin = WindowsFamilyDirectory::open_existing(&state).unwrap();
            pin.child("apply-intents-v1".as_ref(), true).unwrap();
        }
        if mode == "foreign" {
            fs::create_dir_all(fixture.join("other/.git")).unwrap();
            let other = fixture.join("other").canonicalize().unwrap();
            let other_owner = ProjectMutationOwnerV1::for_project(&other).unwrap();
            let other_lease = other_owner.try_mutation().unwrap();
            let before = tree(fixture);
            assert!(WindowsManagementStartupV1::recover(&root, &state, &other_lease).is_err());
            assert!(WindowsManagementStartupV1::recover(&other, &state, &lease).is_err());
            assert_eq!(tree(fixture), before);
            return;
        }
        let accepted = matches!(mode, "idle" | "empty" | "archive");
        let before = tree(fixture);
        assert_eq!(
            C10CompositeBlockerV1::inspect_with_mutation(&root, &state, &lease).is_ok(),
            accepted
        );
        assert_eq!(tree(fixture), before);
        if !accepted {
            assert!(WindowsManagementStartupV1::recover(&root, &state, &lease).is_err());
            assert_eq!(tree(fixture), before);
            assert!(!state.join("management-effects-v1").exists());
            return;
        }
        drop(lease);
        let activity = owner.try_activity().unwrap();
        assert!(
            C10CompositeBlockerV1::inspect_with_activity(&root, &state, &activity)
                .unwrap()
                .is_none()
        );
        assert_eq!(tree(fixture), before);
        drop(activity);
        assert!(
            C10CompositeBlockerV1::inspect_readonly(&root, &state)
                .unwrap()
                .is_none()
        );
        assert_eq!(tree(fixture), before);
        let lease = owner.try_mutation().unwrap();
        let startup = WindowsManagementStartupV1::recover(&root, &state, &lease).unwrap();
        assert!(startup.blocker.is_none());
        assert!(startup.workflow_recovery_issue.is_none());
        drop(startup);
        if mode == "idle" {
            assert!(!state.join("apply-intents-v1").exists());
        }
        let before = tree(fixture);
        let startup = WindowsManagementStartupV1::recover(&root, &state, &lease).unwrap();
        assert!(startup.blocker.is_none());
        assert_eq!(tree(fixture), before);
        return;
    }
    let effects = ManagementEffectStoreV1::open(&root, &lease).unwrap();
    let workflow = SessionWorkflow::new(WorkflowConfig {
        enabled: true,
        initial_phase: Phase::Specify,
        ..WorkflowConfig::default()
    });
    let session = PersistedSession::create_with_id(
        &data,
        &database,
        root.to_str().unwrap(),
        SESSION,
        HistoryMode::Legacy,
        Some(&workflow),
    )
    .unwrap();
    let mut config = workflow.config.clone();
    config.mode = WorkflowMode::Adaptive;
    let candidate = SessionWorkflow::restore_with_artifacts(
        config,
        workflow.gates.clone(),
        workflow.state(),
        workflow.artifact_graph().clone(),
    )
    .unwrap();
    let preview =
        WorkflowChangeOwner::preview(&session, WorkflowEffectInventoryV1::T03, &candidate).unwrap();
    let workflow_owner = WorkflowChangeOwner {
        effects: &effects,
        lease: &lease,
        state_dir: &state,
    };
    let op = ManagementOperationIdV1::random().unwrap();
    workflow_owner
        .prepare_confirmed(&session, &preview, op)
        .unwrap();
    if mode != "prepared" {
        effects
            .start(&lease, &effects.prepared_effect(op).unwrap().unwrap())
            .unwrap();
    }
    if mode == "sync_before_recovery" {
        WindowsFamilyDirectory::open_existing(&state)
            .unwrap()
            .child("sync".as_ref(), true)
            .unwrap();
        let before = tree(fixture);
        assert!(WindowsManagementStartupV1::recover(&root, &state, &lease).is_err());
        assert_eq!(tree(fixture), before);
        assert!(matches!(
            effects.effect(op).unwrap().unwrap().state,
            ManagementEffectStateV1::EffectStarted
        ));
        return;
    }
    if mode == "after" {
        let mut next = session.snapshot().unwrap().state;
        next.workflow_config = Some(SavedWorkflowConfigV1::capture(&candidate.config));
        next.workflow = candidate.state();
        next.gates = candidate.gates.clone();
        next.workflow_artifacts = candidate.artifact_graph().clone();
        session
            .publish_workflow_change(
                preview.before_generation(),
                preview.before_state_hash(),
                next,
            )
            .unwrap();
    }
    if mode == "corrupt" {
        let pin =
            WindowsFamilyDirectory::open_existing(&state.join("workflow-effects-v1")).unwrap();
        let mut f = pin
            .open_file(format!("{}.json", op.as_hex()).as_ref(), true, false)
            .unwrap();
        f.write_all(b"{}").unwrap();
        f.sync_all().unwrap();
    }
    exit_saved(fixture, &session, op);
}
fn run(name: &str, mode: &str) {
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os("POLARIS_STARTUP_CHILD").is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_STARTUP_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_STARTUP_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("production-startup-")
        .tempdir_in(base)
        .unwrap()
        .keep();
    fs::create_dir_all(fixture.join("project/.git")).unwrap();
    let phases = if matches!(mode, "prepared" | "before" | "after" | "corrupt") {
        vec!["write", "read"]
    } else {
        vec!["once"]
    };
    for phase in phases {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env("POLARIS_STARTUP_CHILD", mode)
            .env("POLARIS_STARTUP_FIXTURE", &fixture)
            .env("POLARIS_STARTUP_PHASE", phase)
            .env("POLARIS_DATA_DIR", fixture.join("data"))
            .env("HOME", fixture.join("forged-home"))
            .env("USERPROFILE", fixture.join("forged-profile"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if phase == "write" {
            assert_eq!(
                out.status.code(),
                Some(37),
                "{mode}/{phase}: {stdout}{stderr}"
            );
            assert!(stdout.contains("startup fixture durable before exit"));
        } else {
            assert!(
                out.status.success()
                    && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
                "{mode}/{phase}: {stdout}{stderr}"
            );
        }
    }
}
macro_rules! case {
    ($name:ident,$mode:literal) => {
        #[test]
        fn $name() {
            run(stringify!($name), $mode)
        }
    };
}
case!(
    windows_startup_private_bootstrap_is_idempotent_under_ex,
    "bootstrap"
);
case!(
    windows_startup_requires_real_entry_before_bootstrap,
    "entry"
);
case!(windows_startup_loose_data_root_is_not_repaired, "loose");
case!(windows_startup_absent_intents_ex_sh_readonly, "idle");
case!(
    windows_startup_empty_intent_namespace_ex_sh_readonly,
    "empty"
);
case!(
    windows_startup_canonical_terminal_archive_ex_sh_readonly,
    "archive"
);
case!(
    windows_startup_bad_archive_blocks_before_management_creation,
    "bad_archive"
);
case!(
    windows_startup_partial_intents_block_before_management_creation,
    "partial"
);
case!(
    windows_startup_active_blocks_before_management_creation,
    "active"
);
case!(
    windows_startup_staging_blocks_before_management_creation,
    "staging"
);
case!(
    windows_startup_foreign_project_and_lease_are_readonly,
    "foreign"
);
case!(
    windows_startup_sync_blocks_before_started_becomes_unknown,
    "sync_before_recovery"
);
case!(windows_startup_prepared_restart_reconciles_once, "prepared");
case!(
    windows_startup_started_before_publication_reconciles_once,
    "before"
);
case!(
    windows_startup_started_after_publication_reconciles_once,
    "after"
);
case!(
    windows_startup_corrupt_descriptor_retains_blocker,
    "corrupt"
);
