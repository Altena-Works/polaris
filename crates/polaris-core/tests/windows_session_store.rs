//! Link the production library: fixture environment is not entry authority.
#![cfg(windows)]

use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    conversation_state::{
        ConversationStateV2, ConversationStore, HistoryMode, RewindBranchMetadataV1,
    },
    session_store::PersistedSession,
};
use polaris_provider::Message;
use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const ID: &str = "00000000-0000-4000-8000-000000000001";
const CHILD: &str = "00000000-0000-4000-8000-000000000002";

fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let data = fixture.join("data");
    let database = data.join("memory.sqlite3");
    if mode == "unadmitted" {
        let _private = WindowsPrivateRoot::create_new(&data).unwrap();
        assert!(
            PersistedSession::create_with_id(
                &data,
                &database,
                "project",
                ID,
                HistoryMode::Legacy,
                None
            )
            .is_err()
        );
        assert!(
            ConversationStore::create(
                &data,
                ConversationStateV2::new("project".into(), ID.into()).unwrap()
            )
            .is_err()
        );
        assert!(fs::read_dir(&data).unwrap().next().is_none());
        return;
    }
    // Pin an existing host root first: entry setup must not create real state.
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    let _data = if phase == "read" {
        WindowsPrivateRoot::open_existing(&data)
    } else {
        WindowsPrivateRoot::create_new(&data)
    }
    .unwrap();
    match mode {
        "import" => {
            let messages = [
                Message::user("legacy question"),
                Message::assistant("legacy answer"),
            ];
            let saved = PersistedSession::import(
                &data,
                &database,
                "project",
                HistoryMode::Legacy,
                None,
                &messages,
            )
            .unwrap();
            let snapshot = saved.snapshot().unwrap();
            assert_eq!(snapshot.events.len(), 2);
            assert_eq!(snapshot.state.generation, 1);
            assert_eq!(
                serde_json::to_vec(&snapshot.recent_messages()).unwrap(),
                serde_json::to_vec(&messages).unwrap()
            );
            let reopened =
                PersistedSession::open(&data, &database, "project", &snapshot.state.session_id)
                    .unwrap();
            assert_eq!(
                serde_json::to_vec(&reopened.snapshot().unwrap()).unwrap(),
                serde_json::to_vec(&snapshot).unwrap()
            );
        }
        "restart" => {
            let receipt = fixture.join("expected.json");
            if phase == "write" {
                let saved = PersistedSession::create_with_id(
                    &data,
                    &database,
                    "project",
                    ID,
                    HistoryMode::Legacy,
                    None,
                )
                .unwrap();
                let stale = PersistedSession::open(&data, &database, "project", ID).unwrap();
                saved.append(Message::user("question"), true, None).unwrap();
                saved
                    .append(Message::assistant("answer"), false, None)
                    .unwrap();
                let before = serde_json::to_vec(&saved.snapshot().unwrap()).unwrap();
                assert!(
                    stale
                        .append(Message::user("not saved"), true, None)
                        .is_err()
                );
                let child = saved.fork_with_id(CHILD, &"a".repeat(64)).unwrap();
                assert_eq!(
                    serde_json::to_vec(&saved.snapshot().unwrap()).unwrap(),
                    before
                );
                assert_eq!(child.snapshot().unwrap().events.len(), 2);
                saved.clear().unwrap();
                saved
                    .append(Message::user("new epoch"), true, None)
                    .unwrap();
                fs::write(
                    receipt,
                    serde_json::to_vec(&[saved.snapshot().unwrap(), child.snapshot().unwrap()])
                        .unwrap(),
                )
                .unwrap();
            } else {
                let parent = PersistedSession::open(&data, &database, "project", ID).unwrap();
                let child = PersistedSession::open(&data, &database, "project", CHILD).unwrap();
                assert_eq!(
                    serde_json::to_vec(&[parent.snapshot().unwrap(), child.snapshot().unwrap()])
                        .unwrap(),
                    fs::read(receipt).unwrap()
                );
            }
        }
        "structured" => {
            let session = PersistedSession::create_with_id(
                &data,
                &database,
                "project",
                ID,
                HistoryMode::Structured10,
                None,
            )
            .unwrap();
            assert_eq!(
                session.snapshot().unwrap().state.history_mode,
                HistoryMode::Structured10
            );
            assert_eq!(
                polaris_memory::MemoryStore::open_host_read_only(&database)
                    .unwrap()
                    .structured_memory_schema_version()
                    .unwrap(),
                Some(polaris_memory::structured::STRUCTURED_MEMORY_SCHEMA_VERSION)
            );
            let reopened = PersistedSession::open(&data, &database, "project", ID).unwrap();
            assert_eq!(
                reopened.snapshot().unwrap().state,
                session.snapshot().unwrap().state
            );
        }
        "foreign_database" => {
            fs::write(&database, b"retained foreign database").unwrap();
            let before = fs::read(&database).unwrap();
            assert!(
                PersistedSession::create_with_id(
                    &data,
                    &database,
                    "project",
                    ID,
                    HistoryMode::Legacy,
                    None
                )
                .is_err()
            );
            assert_eq!(fs::read(database).unwrap(), before);
            assert_eq!(fs::read_dir(data).unwrap().count(), 1);
        }
        "reserved" => {
            let saved = PersistedSession::create_with_id(
                &data,
                &database,
                "project",
                ID,
                HistoryMode::Legacy,
                None,
            )
            .unwrap();
            let directory = data.join("sessions-v2").join(ID);
            let marker = fs::read(directory.join("state.json")).unwrap();
            let family = WindowsFamilyDirectory::open_existing(&directory).unwrap();
            let mut file = family
                .open_file(
                    std::ffi::OsStr::new("workspace-head-binding-v1.json"),
                    true,
                    true,
                )
                .unwrap();
            std::io::Write::write_all(&mut file, b"retained unsupported head").unwrap();
            file.sync_all().unwrap();
            drop(file);
            assert!(
                saved
                    .append(Message::user("not saved"), true, None)
                    .is_err()
            );
            assert_eq!(fs::read(directory.join("state.json")).unwrap(), marker);
            assert_eq!(fs::read(directory.join("raw.jsonl")).unwrap(), b"");
        }
        "snapshot_branch" => {
            let state = ConversationStateV2::new("project".into(), ID.into()).unwrap();
            let store = ConversationStore::create(&data, state).unwrap();
            let current = {
                let mut lock = store.lock().unwrap();
                lock.append(Message::user("question"), true).unwrap();
                let before = lock.append(Message::assistant("answer"), false).unwrap();
                lock.publish(&before, before.state.clone()).unwrap();
                let current = lock.snapshot().unwrap();
                let path = lock.save_snapshot(&current).unwrap();
                let bytes = fs::read(&path).unwrap();
                assert_eq!(lock.save_snapshot(&current).unwrap(), path);
                assert_eq!(fs::read(path).unwrap(), bytes);
                current
            };
            assert_eq!(
                serde_json::to_vec(
                    &store
                        .load_snapshot(current.state.generation, &current.raw_hash)
                        .unwrap()
                )
                .unwrap(),
                serde_json::to_vec(&current).unwrap()
            );
            let metadata = RewindBranchMetadataV1 {
                schema_version: 1,
                boundary_id: "boundary".into(),
                origin_session_id: CHILD.into(),
                origin_generation: 2,
                workspace_pre_manifest_id: "before".into(),
                workspace_post_manifest_id: "after".into(),
                branch_initial_raw_offset: current.raw_offset,
                branch_initial_raw_hash: current.raw_hash,
                visible_memory_raw_object_ids: vec!["a".repeat(64)],
            };
            let family = WindowsFamilyDirectory::open_existing(store.directory()).unwrap();
            let mut file = family
                .open_file(std::ffi::OsStr::new("rewind-branch-v1.json"), true, true)
                .unwrap();
            std::io::Write::write_all(&mut file, &serde_json::to_vec(&metadata).unwrap()).unwrap();
            file.sync_all().unwrap();
            drop(file);
            let reopened = ConversationStore::open(&data, "project", ID).unwrap();
            assert_eq!(reopened.rewind_branch_metadata().unwrap(), Some(metadata));
        }
        _ => panic!("unknown native session case"),
    }
}

fn run_case(name: &str, mode: &str) {
    const CHILD_ENV: &str = "POLARIS_M3_SESSION_CHILD";
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os(CHILD_ENV).is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_M3_SESSION_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_M3_SESSION_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("m3-production-session-")
        .tempdir_in(base)
        .unwrap();
    for phase in if mode == "restart" {
        vec!["write", "read"]
    } else {
        vec!["once"]
    } {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1"])
            .env(CHILD_ENV, mode)
            .env("POLARIS_M3_SESSION_FIXTURE", fixture.path())
            .env("POLARIS_M3_SESSION_PHASE", phase)
            .env("HOME", fixture.path().join("forged-home"))
            .env("USERPROFILE", fixture.path().join("forged-profile"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success()
                && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "{mode}/{phase}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

macro_rules! native_case {
    ($name:ident, $mode:literal) => {
        #[test]
        fn $name() {
            run_case(stringify!($name), $mode);
        }
    };
}
native_case!(
    windows_m3_session_production_requires_real_entry,
    "unadmitted"
);
native_case!(
    windows_m3_session_production_sqlite_fork_clear_restart,
    "restart"
);
native_case!(
    windows_m3_session_production_structured_schema_roundtrip,
    "structured"
);
native_case!(
    windows_m3_session_production_preserves_foreign_database,
    "foreign_database"
);
native_case!(
    windows_m3_session_production_sidecar_refuses_before_append,
    "reserved"
);
native_case!(
    windows_m3_session_production_snapshot_and_typed_branch,
    "snapshot_branch"
);
native_case!(windows_m3_session_production_plain_history_import, "import");
