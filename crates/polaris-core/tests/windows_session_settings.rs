//! Production settings owner: native publication, private roots and actual entry.
#![cfg(windows)]
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    conversation_state::{ConversationSnapshot, HistoryMode, content_hash},
    management_effect::*,
    project_mutation::ProjectMutationOwnerV1,
    session_settings::*,
    session_store::PersistedSession,
};
use polaris_provider::Message;
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
const SESSION: &str = "22222222-2222-4222-8222-222222222222";

fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, p: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for e in fs::read_dir(p).unwrap() {
            let p = e.unwrap().path();
            let key = p.strip_prefix(root).unwrap().into();
            if p.is_dir() {
                out.insert(key, None);
                walk(root, &p, out)
            } else {
                let bytes = if fs::metadata(&p).unwrap().len() == 0 {
                    vec![]
                } else {
                    fs::read(&p).unwrap()
                };
                out.insert(key, Some(bytes));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
fn apply(
    owner: &SessionSettingsOwnerV1<'_>,
    session: &PersistedSession,
    initial: &SavedSessionSettingsV1,
    command: SessionSettingsCommandV1,
) -> ConversationSnapshot {
    let op = ManagementOperationIdV1::random().unwrap();
    let snapshot = owner.apply(session, initial, command, op).unwrap();
    assert!(matches!(
        owner.effects.effect(op).unwrap().unwrap().state,
        ManagementEffectStateV1::Completed { .. }
    ));
    snapshot
}
fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let project = fixture.join("project").canonicalize().unwrap();
    let data = fixture.join("data");
    let database = data.join("memory.sqlite3");
    let project_id = project.to_str().unwrap();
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
    let owner = SessionSettingsOwnerV1 {
        effects: &effects,
        lease: &lease,
    };
    let initial =
        SavedSessionSettingsV1::new("fake".into(), "initial-model".into(), "auto".into()).unwrap();
    if phase == "read" {
        let expected: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.join("expected.json")).unwrap()).unwrap();
        let session = PersistedSession::open(&data, &database, project_id, SESSION).unwrap();
        let snapshot = session.snapshot().unwrap();
        let expected_snapshot: ConversationSnapshot =
            serde_json::from_value(expected["snapshot"].clone()).unwrap();
        assert_eq!(snapshot.state, expected_snapshot.state);
        assert_eq!(snapshot.raw_hash, expected_snapshot.raw_hash);
        assert_eq!(snapshot.raw_offset, expected_snapshot.raw_offset);
        let before = tree(fixture);
        if mode.starts_with("unknown_") {
            let op: ManagementOperationIdV1 =
                expected["operation"].as_str().unwrap().parse().unwrap();
            assert!(matches!(
                effects.effect(op).unwrap().unwrap().state,
                ManagementEffectStateV1::OutcomeUnknown {
                    reason: ManagementUnknownReasonV1::ProcessRestart
                }
            ));
            let preview = SessionSettingsOwnerV1::preview(
                &session,
                &initial,
                SessionSettingsCommandV1::Draft {
                    expected_revision: snapshot.state.draft.revision,
                    text: "a retry must not publish".into(),
                },
            )
            .unwrap();
            assert!(owner.prepare(&session, op, &preview).is_err());
            assert_eq!(session.snapshot().unwrap().state, snapshot.state);
        } else {
            assert!(effects.blocker().unwrap().is_none());
        }
        assert_eq!(tree(fixture), before);
        return;
    }
    let session = PersistedSession::create_with_id(
        &data,
        &database,
        project_id,
        SESSION,
        HistoryMode::Legacy,
        None,
    )
    .unwrap();
    if mode == "draft" {
        let snapshot = apply(
            &owner,
            &session,
            &initial,
            SessionSettingsCommandV1::Draft {
                expected_revision: 0,
                text: "未送信\n  下書き".into(),
            },
        );
        assert_eq!(snapshot.state.draft.text, "未送信\n  下書き");
        assert!(snapshot.state.session_settings.is_none());
        assert!(snapshot.events.is_empty());
        let before = tree(fixture);
        for command in [
            SessionSettingsCommandV1::Draft {
                expected_revision: 0,
                text: "stale".into(),
            },
            SessionSettingsCommandV1::Draft {
                expected_revision: 1,
                text: "x".repeat(MAX_DRAFT_BYTES + 1),
            },
        ] {
            assert!(SessionSettingsOwnerV1::preview(&session, &initial, command).is_err());
        }
        assert_eq!(tree(fixture), before);
        let snapshot = apply(
            &owner,
            &session,
            &initial,
            SessionSettingsCommandV1::Draft {
                expected_revision: 1,
                text: " \r\n ".into(),
            },
        );
        assert_eq!(snapshot.state.draft.revision, 2);
        assert!(snapshot.state.draft.text.is_empty());
        assert_eq!(snapshot.raw_hash, content_hash(&[]));
        return;
    }
    if mode == "binding" {
        let endpoint = SavedEndpointV1::from_base_url(Some(
            "http://demo:unused@127.0.0.1:18000/v1?fixture=1#fragment",
        ));
        let binding = SavedBindingV1::new(
            "fake".into(),
            "held-model".into(),
            "auto".into(),
            Some(endpoint),
        )
        .unwrap();
        let snapshot = apply(
            &owner,
            &session,
            &initial,
            SessionSettingsCommandV1::Binding {
                binding: binding.clone(),
            },
        );
        assert_eq!(snapshot.state.held_with, Some(binding.clone()));
        assert!(snapshot.state.session_settings.is_none());
        let snapshot = apply(
            &owner,
            &session,
            &initial,
            SessionSettingsCommandV1::Remember { enabled: true },
        );
        assert_eq!(snapshot.state.held_with, Some(binding));
        assert_eq!(
            snapshot.state.session_settings.unwrap().model,
            "initial-model"
        );
        let bytes = fs::read(session.store.directory().join("state.json")).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("demo") && !text.contains("unused") && !text.contains("fixture=1"));
        return;
    }
    if mode == "stale" {
        let preview = SessionSettingsOwnerV1::preview(
            &session,
            &initial,
            SessionSettingsCommandV1::Remember { enabled: true },
        )
        .unwrap();
        let op = ManagementOperationIdV1::random().unwrap();
        let prepared = owner.prepare(&session, op, &preview).unwrap();
        let before = tree(session.store.directory());
        owner.deny(&prepared).unwrap();
        assert_eq!(tree(session.store.directory()), before);
        assert!(matches!(
            effects.effect(op).unwrap().unwrap().state,
            ManagementEffectStateV1::Denied { .. }
        ));
        let op = ManagementOperationIdV1::random().unwrap();
        let prepared = owner.prepare(&session, op, &preview).unwrap();
        session
            .append(Message::user("published after confirmation"), true, None)
            .unwrap();
        let before = tree(session.store.directory());
        assert!(matches!(
            owner.execute(&session, &prepared),
            Err(SessionSettingsError::StalePreview)
        ));
        assert_eq!(tree(session.store.directory()), before);
        assert!(matches!(
            effects.effect(op).unwrap().unwrap().state,
            ManagementEffectStateV1::Denied { .. }
        ));
        let preview = SessionSettingsOwnerV1::preview(
            &session,
            &initial,
            SessionSettingsCommandV1::Remember { enabled: true },
        )
        .unwrap();
        let op = ManagementOperationIdV1::random().unwrap();
        let prepared = owner.prepare(&session, op, &preview).unwrap();
        owner.execute(&session, &prepared).unwrap();
        let before = tree(fixture);
        assert!(owner.execute(&session, &prepared).is_err());
        assert_eq!(tree(fixture), before);
        return;
    }
    if mode == "roots" {
        let preview = SessionSettingsOwnerV1::preview(
            &session,
            &initial,
            SessionSettingsCommandV1::Remember { enabled: true },
        )
        .unwrap();
        let other = fixture.join("other-project");
        fs::create_dir_all(other.join(".git")).unwrap();
        let foreign_mutation = ProjectMutationOwnerV1::for_project(&other).unwrap();
        let foreign_lease = foreign_mutation.try_mutation().unwrap();
        let foreign = SessionSettingsOwnerV1 {
            effects: &effects,
            lease: &foreign_lease,
        };
        let before = tree(fixture);
        assert!(
            foreign
                .prepare(
                    &session,
                    ManagementOperationIdV1::random().unwrap(),
                    &preview
                )
                .is_err()
        );
        assert_eq!(tree(fixture), before);
        let other_data = fixture.join("other-data");
        WindowsPrivateRoot::create_new(&other_data).unwrap();
        let root = WindowsFamilyDirectory::open_existing(&other_data).unwrap();
        root.child("sessions-v2".as_ref(), true)
            .unwrap()
            .child(SESSION.as_ref(), true)
            .unwrap();
        let mut mismatched = session.clone();
        mismatched.data_root = other_data;
        let before = tree(fixture);
        assert!(
            owner
                .prepare(
                    &mismatched,
                    ManagementOperationIdV1::random().unwrap(),
                    &preview
                )
                .is_err()
        );
        assert_eq!(tree(fixture), before);
        let loose = fixture.join("loose-data");
        fs::create_dir(&loose).unwrap();
        assert!(WindowsPrivateRoot::open_existing(&loose).is_err());
        mismatched.data_root = loose;
        let before = tree(fixture);
        assert!(
            owner
                .prepare(
                    &mismatched,
                    ManagementOperationIdV1::random().unwrap(),
                    &preview
                )
                .is_err()
        );
        assert_eq!(tree(fixture), before);
        apply(
            &owner,
            &session,
            &initial,
            SessionSettingsCommandV1::Remember { enabled: true },
        );
        return;
    }
    if mode == "bad_marker" {
        let preview = SessionSettingsOwnerV1::preview(
            &session,
            &initial,
            SessionSettingsCommandV1::Remember { enabled: true },
        )
        .unwrap();
        let op = ManagementOperationIdV1::random().unwrap();
        let prepared = owner.prepare(&session, op, &preview).unwrap();
        let marker = session.store.directory().join("state.json");
        let bytes = fs::read(&marker).unwrap();
        fs::rename(&marker, fixture.join("retained-state.json")).unwrap();
        fs::write(&marker, &bytes).unwrap();
        let root = WindowsFamilyDirectory::open_existing(session.store.directory()).unwrap();
        assert!(root.open_file("state.json".as_ref(), false, false).is_err());
        let before = tree(session.store.directory());
        assert!(owner.execute(&session, &prepared).is_err());
        assert_eq!(tree(session.store.directory()), before);
        assert!(root.open_file("state.json".as_ref(), false, false).is_err());
        assert!(PersistedSession::open(&data, &database, project_id, SESSION).is_err());
        assert!(matches!(
            effects.effect(op).unwrap().unwrap().state,
            ManagementEffectStateV1::Denied { .. }
        ));
        return;
    }
    if mode == "history" {
        apply(
            &owner,
            &session,
            &initial,
            SessionSettingsCommandV1::History {
                mode: HistoryMode::Strict10,
            },
        );
        let preview = SessionSettingsOwnerV1::preview(
            &session,
            &initial,
            SessionSettingsCommandV1::History {
                mode: HistoryMode::Structured10,
            },
        )
        .unwrap();
        let before = tree(fixture);
        assert!(
            matches!(owner.prepare(&session, ManagementOperationIdV1::random().unwrap(), &preview),
            Err(SessionSettingsError::Session(error)) if error.kind() == std::io::ErrorKind::Unsupported)
        );
        assert_eq!(tree(fixture), before);
        assert_eq!(
            session.snapshot().unwrap().state.history_mode,
            HistoryMode::Strict10
        );
        session
            .append(Message::user("actual source history"), true, None)
            .unwrap();
        let before = tree(fixture);
        assert!(
            SessionSettingsOwnerV1::preview(
                &session,
                &initial,
                SessionSettingsCommandV1::History {
                    mode: HistoryMode::Legacy
                }
            )
            .is_err()
        );
        assert_eq!(tree(fixture), before);
        return;
    }
    if mode.starts_with("unknown_") {
        let before = session.snapshot().unwrap();
        let preview = SessionSettingsOwnerV1::preview(
            &session,
            &initial,
            SessionSettingsCommandV1::Draft {
                expected_revision: 0,
                text: "interrupted draft".into(),
            },
        )
        .unwrap();
        let op = ManagementOperationIdV1::random().unwrap();
        owner.prepare(&session, op, &preview).unwrap();
        let prepared = effects.prepared_effect(op).unwrap().unwrap();
        effects.start(&lease, &prepared).unwrap();
        if mode == "unknown_after" {
            session
                .publish_session_change(
                    preview.before_generation(),
                    &content_hash(&serde_json::to_vec(&before.state).unwrap()),
                    preview.candidate().clone(),
                )
                .unwrap();
        }
        fs::write(fixture.join("expected.json"),serde_json::to_vec(&serde_json::json!({"snapshot":session.snapshot().unwrap(),"operation":op.as_hex()})).unwrap()).unwrap();
        println!("settings durable before exit");
        std::io::stdout().flush().unwrap();
        std::process::exit(37);
    }
    apply(
        &owner,
        &session,
        &initial,
        SessionSettingsCommandV1::Remember { enabled: true },
    );
    for mode in [
        ToolMemoryModeV1::History,
        ToolMemoryModeV1::Retrieval,
        ToolMemoryModeV1::Off,
    ] {
        apply(
            &owner,
            &session,
            &initial,
            SessionSettingsCommandV1::ToolMemory { mode },
        );
    }
    apply(
        &owner,
        &session,
        &initial,
        SessionSettingsCommandV1::EmbeddingEndpoint {
            embedding: Some(
                SavedToolEmbeddingV1::new("http://localhost:18001/v1".into(), "embed-a".into())
                    .unwrap(),
            ),
        },
    );
    apply(
        &owner,
        &session,
        &initial,
        SessionSettingsCommandV1::EmbeddingModel {
            embedding: Some(
                SavedToolEmbeddingV1::new("http://127.0.0.1:18001/v1".into(), "embed-b".into())
                    .unwrap(),
            ),
        },
    );
    let revision = session
        .snapshot()
        .unwrap()
        .state
        .session_settings
        .unwrap()
        .revision;
    apply(
        &owner,
        &session,
        &initial,
        SessionSettingsCommandV1::Configure {
            expected_revision: revision,
            provider: "fake".into(),
            model: "saved-model".into(),
            effort: "auto".into(),
        },
    );
    let revision = session
        .snapshot()
        .unwrap()
        .state
        .session_settings
        .unwrap()
        .revision;
    apply(
        &owner,
        &session,
        &initial,
        SessionSettingsCommandV1::RoleBindings {
            expected_revision: revision,
            bindings: BTreeMap::from([("worker".into(), "dwarf".into())]),
        },
    );
    apply(
        &owner,
        &session,
        &initial,
        SessionSettingsCommandV1::Draft {
            expected_revision: 0,
            text: "保存済みの未送信下書き".into(),
        },
    );
    apply(
        &owner,
        &session,
        &initial,
        SessionSettingsCommandV1::Binding {
            binding: SavedBindingV1::new("fake".into(), "held-model".into(), "auto".into(), None)
                .unwrap(),
        },
    );
    apply(
        &owner,
        &session,
        &initial,
        SessionSettingsCommandV1::Goal {
            expected_revision: 0,
            operation: GoalOperationV1::Set {
                text: "fixture goal".into(),
            },
        },
    );
    let snapshot = session.snapshot().unwrap();
    assert_eq!(
        snapshot.state.session_settings.as_ref().unwrap().model,
        "saved-model"
    );
    assert_eq!(
        snapshot.state.held_with.as_ref().unwrap().model,
        "held-model"
    );
    assert_eq!(snapshot.state.draft.revision, 1);
    assert!(snapshot.events.is_empty());
    assert_eq!(snapshot.raw_hash, content_hash(&[]));
    fs::write(
        fixture.join("expected.json"),
        serde_json::to_vec(&serde_json::json!({"snapshot":snapshot})).unwrap(),
    )
    .unwrap();
    println!("settings durable before exit");
    std::io::stdout().flush().unwrap();
    std::process::exit(37);
}
fn run(name: &str, mode: &str) {
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os("POLARIS_SETTINGS_CHILD").is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_SETTINGS_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_SETTINGS_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("production-settings-")
        .tempdir_in(base)
        .unwrap()
        .keep();
    fs::create_dir_all(fixture.join("project/.git")).unwrap();
    let phases = if mode == "entry" {
        vec!["write", "unadmitted"]
    } else if mode == "roundtrip" || mode.starts_with("unknown_") {
        vec!["write", "read"]
    } else {
        vec!["once"]
    };
    for phase in phases {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env("POLARIS_SETTINGS_CHILD", mode)
            .env("POLARIS_SETTINGS_FIXTURE", &fixture)
            .env("POLARIS_SETTINGS_PHASE", phase)
            .env("POLARIS_DATA_DIR", fixture.join("data"))
            .env("HOME", fixture.join("forged-home"))
            .env("USERPROFILE", fixture.join("forged-profile"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        if phase == "write" {
            assert_eq!(
                out.status.code(),
                Some(37),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(stdout.contains("settings durable before exit"));
        } else {
            assert!(
                out.status.success()
                    && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
                "{mode}/{phase}: {stdout}{}",
                String::from_utf8_lossy(&out.stderr)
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
case!(windows_settings_production_roundtrip, "roundtrip");
case!(windows_settings_production_draft_cas_and_bounds, "draft");
case!(
    windows_settings_production_binding_is_independent,
    "binding"
);
case!(
    windows_settings_production_denied_stale_and_no_replay,
    "stale"
);
case!(
    windows_settings_production_foreign_namespace_and_lease,
    "roots"
);
case!(
    windows_settings_production_bad_marker_no_acl_repair,
    "bad_marker"
);
case!(
    windows_settings_production_proven_empty_history_only,
    "history"
);
case!(
    windows_settings_production_unknown_before_publication,
    "unknown_before"
);
case!(
    windows_settings_production_unknown_after_publication,
    "unknown_after"
);
case!(windows_settings_production_requires_real_entry, "entry");
