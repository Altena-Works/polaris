//! Production workflow metadata owner with actual Windows entry and restart.
#![cfg(windows)]
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    conversation_state::{ConversationSnapshot, HistoryMode, SavedWorkflowConfigV1, content_hash},
    management_effect::*,
    project_mutation::ProjectMutationOwnerV1,
    session_store::PersistedSession,
    workflow::{Phase, SessionWorkflow, WorkflowConfig, WorkflowMode},
};
use polaris_provider::Message;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
const SESSION: &str = "33333333-3333-4333-8333-333333333333";
const CHILD: &str = "44444444-4444-4444-8444-444444444444";

fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let key = path.strip_prefix(root).unwrap().into();
            if path.is_dir() {
                out.insert(key, None);
                walk(root, &path, out);
            } else {
                let bytes = if fs::metadata(&path).unwrap().len() == 0 {
                    vec![]
                } else {
                    fs::read(&path).unwrap()
                };
                out.insert(key, Some(bytes));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
fn changed(workflow: &SessionWorkflow) -> SessionWorkflow {
    let mut config = workflow.config.clone();
    config.mode = WorkflowMode::Adaptive;
    SessionWorkflow::restore_with_artifacts(
        config,
        workflow.gates.clone(),
        workflow.state(),
        workflow.artifact_graph().clone(),
    )
    .unwrap()
}
fn exact(actual: &ConversationSnapshot, expected: &ConversationSnapshot) {
    assert_eq!(actual.state, expected.state);
    assert_eq!(actual.raw_offset, expected.raw_offset);
    assert_eq!(actual.raw_hash, expected.raw_hash);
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
    println!("workflow durable before exit");
    std::io::stdout().flush().unwrap();
    std::process::exit(37)
}
fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let project = fixture.join("project").canonicalize().unwrap();
    let project_id = project.to_str().unwrap();
    let data = fixture.join("data");
    let database = data.join("memory.sqlite3");
    if phase == "unadmitted" {
        let before = tree(fixture);
        assert!(ProjectMutationOwnerV1::for_project(&project).is_err());
        assert!(PersistedSession::open(&data, &database, project_id, SESSION).is_err());
        assert_eq!(tree(fixture), before);
        return;
    }
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    let mutation = ProjectMutationOwnerV1::for_project(&project).unwrap();
    let lease = mutation.try_mutation().unwrap();
    let effects = ManagementEffectStoreV1::open(&project, &lease).unwrap();
    let state = effects.state_dir();
    let owner = WorkflowChangeOwner {
        effects: &effects,
        lease: &lease,
        state_dir: state,
    };
    let descriptors = state.join("workflow-effects-v1");
    if phase == "read" {
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.join("expected.json")).unwrap()).unwrap();
        let expected: ConversationSnapshot =
            serde_json::from_value(saved["snapshot"].clone()).unwrap();
        let op: ManagementOperationIdV1 =
            serde_json::from_value(saved["operation"].clone()).unwrap();
        let session = PersistedSession::open(&data, &database, project_id, SESSION).unwrap();
        exact(&session.snapshot().unwrap(), &expected);
        let source = tree(session.store.directory());
        if mode == "tamper" {
            assert!(owner.recover(&data, &database, project_id).is_err());
            assert!(matches!(
                effects.effect(op).unwrap().unwrap().state,
                ManagementEffectStateV1::OutcomeUnknown { .. }
            ));
        } else {
            owner.recover(&data, &database, project_id).unwrap();
            let status = effects.effect(op).unwrap().unwrap().state;
            match mode {
                "prepared" | "missing" => {
                    assert!(matches!(status, ManagementEffectStateV1::Denied { .. }))
                }
                "before" => assert!(matches!(
                    status,
                    ManagementEffectStateV1::ReconciledAbandon { .. }
                )),
                _ => assert!(matches!(status, ManagementEffectStateV1::Completed { .. })),
            }
            assert!(effects.blocker().unwrap().is_none());
            assert!(!descriptors.join(format!("{}.json", op.as_hex())).exists());
            let before = tree(fixture);
            owner.recover(&data, &database, project_id).unwrap();
            assert_eq!(tree(fixture), before);
            if mode == "missing" {
                assert!(!descriptors.exists());
            }
        }
        exact(&session.snapshot().unwrap(), &expected);
        assert_eq!(tree(session.store.directory()), source);
        return;
    }
    let workflow = SessionWorkflow::new(WorkflowConfig {
        enabled: true,
        initial_phase: Phase::Specify,
        ..WorkflowConfig::default()
    });
    let session = PersistedSession::create_with_id(
        &data,
        &database,
        project_id,
        SESSION,
        HistoryMode::Legacy,
        Some(&workflow),
    )
    .unwrap();
    session
        .append(Message::user("real workflow input"), true, Some(&workflow))
        .unwrap();
    let candidate = changed(&workflow);
    let before = session.snapshot().unwrap();
    let preview =
        WorkflowChangeOwner::preview(&session, WorkflowEffectInventoryV1::T03, &candidate).unwrap();
    let op = ManagementOperationIdV1::random().unwrap();
    if mode == "idle" {
        let before = tree(fixture);
        owner.recover(&data, &database, project_id).unwrap();
        assert_eq!(tree(fixture), before);
        assert!(!descriptors.exists());
        return;
    }
    if mode == "foreign" {
        fs::create_dir_all(fixture.join("other/.git")).unwrap();
        let other = fixture.join("other").canonicalize().unwrap();
        let other_owner = ProjectMutationOwnerV1::for_project(&other).unwrap();
        let other_lease = other_owner.try_mutation().unwrap();
        let other_effects = ManagementEffectStoreV1::open(&other, &other_lease).unwrap();
        let private = WindowsPrivateRoot::create_new(&fixture.join("private-state")).unwrap();
        drop(private);
        for wrong in [
            WorkflowChangeOwner {
                effects: &effects,
                lease: &other_lease,
                state_dir: state,
            },
            WorkflowChangeOwner {
                effects: &other_effects,
                lease: &lease,
                state_dir: state,
            },
            WorkflowChangeOwner {
                effects: &effects,
                lease: &lease,
                state_dir: &fixture.join("private-state"),
            },
            WorkflowChangeOwner {
                effects: &other_effects,
                lease: &other_lease,
                state_dir: other_effects.state_dir(),
            },
        ] {
            let before = tree(fixture);
            assert!(wrong.prepare_confirmed(&session, &preview, op).is_err());
            assert_eq!(tree(fixture), before);
        }
        return;
    }
    if mode == "unsupported" {
        let mut graph = workflow.artifact_graph().clone();
        graph.revision = 1;
        let unsupported = SessionWorkflow::restore_with_artifacts(
            candidate.config.clone(),
            workflow.gates.clone(),
            workflow.state(),
            graph,
        )
        .unwrap();
        let before = tree(fixture);
        assert!(
            PersistedSession::create_with_id(
                &data,
                &database,
                project_id,
                CHILD,
                HistoryMode::Legacy,
                Some(&unsupported)
            )
            .is_err()
        );
        assert!(
            session
                .append(Message::user("must not append"), true, Some(&unsupported))
                .is_err()
        );
        let p =
            WorkflowChangeOwner::preview(&session, WorkflowEffectInventoryV1::F15, &unsupported)
                .unwrap();
        assert!(owner.prepare_confirmed(&session, &p, op).is_err());
        assert!(effects.effect(op).unwrap().is_none());
        assert_eq!(tree(fixture), before);
        return;
    }
    if matches!(mode, "loose" | "inherited" | "collision" | "quota" | "gc") {
        if mode == "loose" {
            fs::create_dir(&descriptors).unwrap();
        } else {
            let parent = WindowsFamilyDirectory::open_existing(state).unwrap();
            let root = parent
                .child(OsStr::new("workflow-effects-v1"), true)
                .unwrap();
            if mode == "inherited" {
                fs::write(descriptors.join("unqualified.bin"), b"inherited DACL").unwrap();
            }
            if mode == "collision" {
                let mut f = root
                    .open_file(OsStr::new(&format!("{}.json", op.as_hex())), true, true)
                    .unwrap();
                f.write_all(b"retained collision").unwrap();
                f.sync_all().unwrap();
            }
            if mode == "quota" {
                let mut f = root
                    .open_file(OsStr::new("retained.bin"), true, true)
                    .unwrap();
                f.write_all(b"original-prefix").unwrap();
                f.set_len(64 * 1024 * 1024 + 1).unwrap();
                f.sync_all().unwrap();
                let version = f.version().unwrap();
                drop(f);
                drop(root);
                drop(parent);
                assert!(owner.prepare_confirmed(&session, &preview, op).is_err());
                let root = WindowsFamilyDirectory::open_existing(&descriptors).unwrap();
                let f = root
                    .open_file(OsStr::new("retained.bin"), false, false)
                    .unwrap();
                assert_eq!(f.version().unwrap(), version);
                exact(&session.snapshot().unwrap(), &before);
                assert!(matches!(
                    effects.effect(op).unwrap().unwrap().state,
                    ManagementEffectStateV1::Denied {
                        reason: ManagementDenialReasonV1::ResourceUnavailable
                    }
                ));
                return;
            }
        }
        if mode != "gc" {
            let source = tree(session.store.directory());
            let retained = tree(&descriptors);
            assert!(owner.prepare_confirmed(&session, &preview, op).is_err());
            assert_eq!(tree(&descriptors), retained);
            assert_eq!(tree(session.store.directory()), source);
            assert!(matches!(
                effects.effect(op).unwrap().unwrap().state,
                ManagementEffectStateV1::Denied { .. }
            ));
            return;
        }
    }
    if mode == "stale" {
        session
            .append(Message::user("intervening input"), true, Some(&workflow))
            .unwrap();
        let before = tree(fixture);
        assert!(owner.prepare_confirmed(&session, &preview, op).is_err());
        assert_eq!(tree(fixture), before);
        return;
    }
    let prepared = owner.prepare_confirmed(&session, &preview, op).unwrap();
    if matches!(mode, "prepared" | "missing") {
        if mode == "missing" {
            fs::remove_file(descriptors.join(format!("{}.json", op.as_hex()))).unwrap();
            fs::remove_dir(&descriptors).unwrap();
        }
        exit_saved(fixture, &session, op);
    }
    if matches!(mode, "before" | "after" | "tamper") {
        let typed = effects.prepared_effect(op).unwrap().unwrap();
        effects.start(&lease, &typed).unwrap();
        if mode == "after" {
            let mut next = before.state.clone();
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
        if mode == "tamper" {
            let root = WindowsFamilyDirectory::open_existing(&descriptors).unwrap();
            let mut f = root
                .open_file(OsStr::new(&format!("{}.json", op.as_hex())), true, false)
                .unwrap();
            f.write_all(b"{}").unwrap();
            f.sync_all().unwrap();
        }
        exit_saved(fixture, &session, op);
    }
    let published = owner.execute(&session, &prepared).unwrap();
    assert_eq!(published.state.generation, before.state.generation + 1);
    assert_eq!(
        published
            .state
            .workflow_config
            .as_ref()
            .unwrap()
            .config
            .mode,
        WorkflowMode::Adaptive
    );
    assert_eq!(published.raw_hash, before.raw_hash);
    assert_eq!(published.raw_offset, before.raw_offset);
    assert!(matches!(
        effects.effect(op).unwrap().unwrap().state,
        ManagementEffectStateV1::Completed { .. }
    ));
    assert!(!descriptors.join(format!("{}.json", op.as_hex())).exists());
    let no_replay = tree(fixture);
    assert!(owner.execute(&session, &prepared).is_err());
    assert_eq!(tree(fixture), no_replay);
    if mode == "gc" {
        let parent = WindowsFamilyDirectory::open_existing(&descriptors).unwrap();
        let mut f = parent
            .open_file(OsStr::new(&format!("{}.json", op.as_hex())), true, true)
            .unwrap();
        f.write_all(b"terminal debris").unwrap();
        drop(f);
        drop(parent);
        let mut config = candidate.config.clone();
        config.mode = WorkflowMode::Manual;
        let next = SessionWorkflow::restore_with_artifacts(
            config,
            candidate.gates.clone(),
            candidate.state(),
            candidate.artifact_graph().clone(),
        )
        .unwrap();
        let p =
            WorkflowChangeOwner::preview(&session, WorkflowEffectInventoryV1::T04, &next).unwrap();
        let second = ManagementOperationIdV1::random().unwrap();
        let prepared = owner.prepare_confirmed(&session, &p, second).unwrap();
        assert!(!descriptors.join(format!("{}.json", op.as_hex())).exists());
        owner.execute(&session, &prepared).unwrap();
        return;
    }
    let (restored, needs) = session.prepare_workflow(WorkflowConfig::default()).unwrap();
    assert!(!needs);
    assert_eq!(restored.config.mode, WorkflowMode::Adaptive);
    session
        .append(Message::assistant("saved response"), false, Some(&restored))
        .unwrap();
    session.checkpoint(Some(&restored)).unwrap();
    let fork = session
        .fork_with_id(CHILD, &content_hash(b"workflow fork"))
        .unwrap();
    assert_eq!(
        fork.snapshot().unwrap().state.workflow_config,
        session.snapshot().unwrap().state.workflow_config
    );
    exit_saved(fixture, &session, op);
}
fn run(name: &str, mode: &str) {
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os("POLARIS_WORKFLOW_CHILD").is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_WORKFLOW_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_WORKFLOW_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("production-workflow-")
        .tempdir_in(base)
        .unwrap()
        .keep();
    fs::create_dir_all(fixture.join("project/.git")).unwrap();
    let phases = if mode == "entry" {
        vec!["write", "unadmitted"]
    } else if matches!(
        mode,
        "roundtrip" | "prepared" | "missing" | "before" | "after" | "tamper"
    ) {
        vec!["write", "read"]
    } else {
        vec!["once"]
    };
    for phase in phases {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env("POLARIS_WORKFLOW_CHILD", mode)
            .env("POLARIS_WORKFLOW_FIXTURE", &fixture)
            .env("POLARIS_WORKFLOW_PHASE", phase)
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
            assert!(stdout.contains("workflow durable before exit"));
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
case!(windows_workflow_roundtrip_append_restore_fork, "roundtrip");
case!(windows_workflow_idle_recovery_does_not_create, "idle");
case!(windows_workflow_foreign_project_lease_and_root, "foreign");
case!(
    windows_workflow_stage2_is_rejected_before_prepare,
    "unsupported"
);
case!(windows_workflow_stale_preview_is_readonly, "stale");
case!(windows_workflow_loose_root_is_not_repaired, "loose");
case!(windows_workflow_inherited_file_is_not_repaired, "inherited");
case!(windows_workflow_collision_does_not_clobber, "collision");
case!(windows_workflow_actual_descriptor_byte_quota, "quota");
case!(windows_workflow_terminal_only_descriptor_gc, "gc");
case!(windows_workflow_restart_denies_prepared, "prepared");
case!(
    windows_workflow_restart_prepared_missing_descriptor,
    "missing"
);
case!(windows_workflow_restart_before_publication, "before");
case!(windows_workflow_restart_after_publication, "after");
case!(windows_workflow_corrupt_unknown_retains_blocker, "tamper");
case!(windows_workflow_requires_real_entry, "entry");
