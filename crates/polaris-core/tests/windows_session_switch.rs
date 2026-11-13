//! Real entry/lease session switching and fresh-process reopen, without providers.
#![cfg(windows)]
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    conversation_state::HistoryMode,
    management_effect::*,
    project_mutation::{ProjectMutationError, ProjectMutationOwnerV1},
    session_store::PersistedSession,
    session_switch::SessionSwitchOwner,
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
fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let project = fixture.join("project").canonicalize().unwrap();
    let data = fixture.join("data");
    let database = data.join("memory.sqlite3");
    let project_id = project.to_str().unwrap();
    if phase == "unadmitted" {
        let before = tree(fixture);
        assert!(ProjectMutationOwnerV1::for_project(&project).is_err());
        assert_eq!(tree(fixture), before);
        return;
    }
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    let owner = ProjectMutationOwnerV1::for_project(&project).unwrap();
    if phase == "contend" {
        assert!(matches!(
            owner.try_mutation(),
            Err(ProjectMutationError::Busy)
        ));
        return;
    }
    let lease = owner.try_mutation().unwrap();
    let state = lease.store_root().parent().unwrap().to_owned();
    let effects = ManagementEffectStoreV1::open(&project, &lease).unwrap();
    let switch = SessionSwitchOwner {
        effects: &effects,
        lease: &lease,
        state_dir: &state,
    };
    if phase == "read" {
        let expected: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.join("expected.json")).unwrap()).unwrap();
        let before = tree(fixture);
        switch.recover(&data, &database, project_id).unwrap();
        for key in ["new", "fork"] {
            let id = expected[key]["id"].as_str().unwrap();
            let session = PersistedSession::open(&data, &database, project_id, id).unwrap();
            assert_eq!(
                session.snapshot().unwrap().raw_hash,
                expected[key]["raw_hash"].as_str().unwrap()
            );
        }
        assert!(effects.blocker().unwrap().is_none());
        assert_eq!(tree(fixture), before);
        return;
    }
    if mode == "busy" {
        let before = tree(fixture);
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &std::env::var("POLARIS_SWITCH_TEST_NAME").unwrap(),
                "--test-threads=1",
                "--nocapture",
            ])
            .env("POLARIS_SWITCH_PHASE", "contend")
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(tree(fixture), before);
        assert!(!state.join("session-switches-v1").exists());
        return;
    }
    let source = PersistedSession::create_with_id(
        &data,
        &database,
        project_id,
        "11111111-1111-4111-8111-111111111111",
        HistoryMode::Legacy,
        None,
    )
    .unwrap();
    source
        .append(Message::user("retained source conversation"), true, None)
        .unwrap();
    if mode == "inventory" {
        let before = tree(fixture);
        assert!(
            switch
                .create_new(
                    Some(&source),
                    &data,
                    &database,
                    project_id,
                    HistoryMode::Legacy,
                    None,
                    ManagementInventoryIdV1::parse("T16").unwrap()
                )
                .is_err()
        );
        assert!(
            switch
                .fork(&source, ManagementInventoryIdV1::parse("T06").unwrap())
                .is_err()
        );
        assert_eq!(tree(fixture), before);
        assert!(!state.join("session-switches-v1").exists());
        return;
    }
    if mode == "namespace" || mode == "foreign" {
        if mode == "namespace" {
            WindowsFamilyDirectory::open_existing(&state)
                .unwrap()
                .child("SYNC".as_ref(), true)
                .unwrap();
        } else {
            fs::create_dir(state.join("session-switches-v1")).unwrap();
            fs::write(state.join("session-switches-v1/retained"), b"foreign bytes").unwrap();
        }
        let before = tree(fixture);
        assert!(
            switch
                .create_new(
                    Some(&source),
                    &data,
                    &database,
                    project_id,
                    HistoryMode::Legacy,
                    None,
                    ManagementInventoryIdV1::parse("T06").unwrap()
                )
                .is_err()
        );
        assert!(
            switch
                .fork(&source, ManagementInventoryIdV1::parse("T16").unwrap())
                .is_err()
        );
        assert_eq!(tree(fixture), before);
        return;
    }
    let source_before = source.snapshot().unwrap();
    let new = switch
        .create_new(
            Some(&source),
            &data,
            &database,
            project_id,
            HistoryMode::Legacy,
            None,
            ManagementInventoryIdV1::parse("T06").unwrap(),
        )
        .unwrap();
    let fork = switch
        .fork(&source, ManagementInventoryIdV1::parse("T16").unwrap())
        .unwrap();
    let new_snapshot = new.snapshot().unwrap();
    let fork_snapshot = fork.snapshot().unwrap();
    assert_ne!(
        new_snapshot.state.session_id,
        fork_snapshot.state.session_id
    );
    assert_eq!(
        new_snapshot.raw_hash,
        polaris_core::conversation_state::content_hash(&[])
    );
    assert_eq!(source.snapshot().unwrap().raw_hash, source_before.raw_hash);
    assert!(!fork_snapshot.events.is_empty());
    assert!(effects.blocker().unwrap().is_none());
    if mode == "restart" || mode == "entry" {
        fs::write(fixture.join("expected.json"),serde_json::to_vec(&serde_json::json!({"new":{"id":new_snapshot.state.session_id,"raw_hash":new_snapshot.raw_hash},"fork":{"id":fork_snapshot.state.session_id,"raw_hash":fork_snapshot.raw_hash}})).unwrap()).unwrap();
        println!("switch children durable before exit");
        std::io::stdout().flush().unwrap();
        std::process::exit(37);
    }
    let before = tree(fixture);
    switch.recover(&data, &database, project_id).unwrap();
    assert_eq!(tree(fixture), before);
}
fn run(name: &str, mode: &str) {
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os("POLARIS_SWITCH_CHILD").is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_SWITCH_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_SWITCH_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("production-switch-")
        .tempdir_in(base)
        .unwrap()
        .keep();
    fs::create_dir_all(fixture.join("project/.git")).unwrap();
    let phases = if mode == "restart" {
        vec!["write", "read"]
    } else if mode == "entry" {
        vec!["write", "unadmitted"]
    } else {
        vec!["write"]
    };
    for phase in phases {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env("POLARIS_SWITCH_CHILD", mode)
            .env("POLARIS_SWITCH_FIXTURE", &fixture)
            .env("POLARIS_SWITCH_PHASE", phase)
            .env("POLARIS_SWITCH_TEST_NAME", name)
            .env("POLARIS_DATA_DIR", fixture.join("data"))
            .env("HOME", fixture.join("forged-home"))
            .env("USERPROFILE", fixture.join("forged-profile"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        if (mode == "restart" || mode == "entry") && phase == "write" {
            assert_eq!(
                out.status.code(),
                Some(37),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(stdout.contains("switch children durable before exit"));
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
case!(windows_switch_production_new_and_fork, "normal");
case!(windows_switch_production_process_contention, "busy");
case!(
    windows_switch_production_wrong_inventory_no_writes,
    "inventory"
);
case!(
    windows_switch_production_sync_namespace_refuses,
    "namespace"
);
case!(
    windows_switch_production_foreign_descriptors_refuse,
    "foreign"
);
case!(windows_switch_production_abrupt_restart, "restart");
case!(windows_switch_production_requires_real_entry, "entry");
