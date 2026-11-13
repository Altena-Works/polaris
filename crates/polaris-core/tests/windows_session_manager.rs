//! Production admission ledger: native private storage and real entry admission.
#![cfg(windows)]
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    desktop_store::{SessionManagerStore, StoreError},
    session_manager::{SessionId, SessionManagerV1},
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

fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, path: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(path).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                walk(root, &p, out)
            } else {
                // A held zero-length lock must not issue ReadFile on its locked byte.
                let bytes = if fs::metadata(&p).unwrap().len() == 0 {
                    vec![]
                } else {
                    fs::read(&p).unwrap()
                };
                out.insert(p.strip_prefix(root).unwrap().into(), bytes);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let root = fixture.join("root");
    let current = SessionId::new("current").unwrap();
    if mode == "unadmitted" {
        WindowsPrivateRoot::create_new(&root).unwrap();
        let before = tree(&root);
        assert!(SessionManagerStore::open_owned(&root).is_err());
        assert!(SessionManagerStore::open_family_owned(&root, &current).is_err());
        assert_eq!(tree(&root), before);
        return;
    }
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    if mode == "loose" {
        fs::create_dir(&root).unwrap();
        assert!(WindowsPrivateRoot::open_existing(&root).is_err());
        let before = tree(&root);
        assert!(SessionManagerStore::open_owned(&root).is_err());
        assert_eq!(tree(&root), before);
        return;
    }
    if phase == "write" {
        WindowsPrivateRoot::create_new(&root).unwrap();
    }
    if mode == "bad_index" {
        let pin = WindowsFamilyDirectory::open_existing(&root).unwrap();
        let mut file = pin
            .open_file("family-index.v1.json".as_ref(), true, true)
            .unwrap();
        file.write_all(b"{bad").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let before = tree(&root);
        assert!(SessionManagerStore::open_family_owned(&root, &current).is_err());
        assert_eq!(tree(&root), before);
        return;
    }
    if mode == "foreign_family" {
        let foreign = root.join("foreign");
        fs::create_dir(&foreign).unwrap();
        fs::write(foreign.join("evidence"), b"retained foreign bytes").unwrap();
        assert!(WindowsPrivateRoot::open_existing(&foreign).is_err());
        let before = tree(&root);
        assert!(SessionManagerStore::open_family_owned(&root, &current).is_err());
        assert_eq!(tree(&root), before);
        return;
    }
    if mode == "foreign_file" || mode == "invalid_family" {
        let pin = WindowsFamilyDirectory::open_existing(&root).unwrap();
        if mode == "foreign_file" {
            let mut file = pin.open_file("unexpected".as_ref(), true, true).unwrap();
            file.write_all(b"retained private leaf").unwrap();
            file.sync_all().unwrap();
        } else {
            assert!(SessionId::new("invalid name").is_err());
            pin.child("invalid name".as_ref(), true).unwrap();
        }
        let before = tree(&root);
        assert!(SessionManagerStore::open_family_owned(&root, &current).is_err());
        assert_eq!(tree(&root), before);
        return;
    }
    if mode == "missing_index_lock" {
        let (store, _) = SessionManagerStore::open_family_owned(&root, &current).unwrap();
        drop(store);
        fs::remove_file(root.join("family-index.lock")).unwrap();
        let before = tree(&root);
        assert!(SessionManagerStore::open_family_owned(&root, &current).is_err());
        assert_eq!(tree(&root), before);
        return;
    }
    if mode == "family" {
        let (store, state) = SessionManagerStore::open_family_owned(&root, &current).unwrap();
        assert!(matches!(
            SessionManagerStore::open_family_owned(&root, &current),
            Err(StoreError::Busy)
        ));
        drop(store);
        let before = tree(&root);
        assert_eq!(
            SessionManagerStore::inspect_family_owned(&root, &current).unwrap(),
            Some(state)
        );
        assert_eq!(tree(&root), before);
        let child = SessionId::new("child").unwrap();
        SessionManagerStore::create_family_owned(&root, &child, |_| Ok(())).unwrap();
        let (child_store, child_state) =
            SessionManagerStore::open_family_owned(&root, &child).unwrap();
        assert!(child_state.sessions.contains_key(&child));
        drop(child_store);
        assert!(
            SessionManagerStore::open_family_owned(&root, &current)
                .unwrap()
                .1
                .sessions
                .contains_key(&current)
        );
        return;
    }
    let store = SessionManagerStore::open_owned(&root).unwrap();
    if phase == "read" {
        let expected: SessionManagerV1 =
            serde_json::from_slice(&fs::read(fixture.join("expected.json")).unwrap()).unwrap();
        assert_eq!(store.load().unwrap(), Some(expected));
        return;
    }
    let mut state = SessionManagerV1::new(current.clone());
    store.initialize(&state).unwrap();
    assert!(matches!(
        SessionManagerStore::open_owned(&root),
        Err(StoreError::Busy)
    ));
    if mode == "restart" {
        let mut next = state.clone();
        next.observe_session_revisions(&current, state.revision, 1, 0)
            .unwrap();
        store
            .persist_observed(state.revision, &next, &current, 1, 0)
            .unwrap();
        let before = tree(&root);
        assert!(store.persist(state.revision, &state).is_err());
        assert_eq!(tree(&root), before);
        state = next;
        fs::write(
            fixture.join("expected.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        println!("manager durable before exit");
        std::io::stdout().flush().unwrap();
        std::process::exit(37);
    }
    drop(store);
    let manager = root.join("session-manager-v1");
    if mode == "corrupt" {
        fs::write(manager.join("state-0.json"), b"{corrupt").unwrap();
    }
    if mode == "missing_owner" {
        fs::remove_file(manager.join("owner.lock")).unwrap();
    }
    if mode == "foreign_leaf" {
        fs::write(manager.join("foreign"), b"retained foreign bytes").unwrap();
    }
    if mode == "torn" {
        let path = manager.join("commits.jsonl");
        let original = fs::read(&path).unwrap();
        let mut torn = original.clone();
        torn.extend_from_slice(b"{torn");
        fs::write(&path, torn).unwrap();
        let reopened = SessionManagerStore::open_owned(&root).unwrap();
        assert_eq!(reopened.load().unwrap(), Some(state));
        assert_eq!(fs::read(path).unwrap(), original);
        return;
    }
    let before = tree(&root);
    assert!(SessionManagerStore::open_owned(&root).is_err());
    assert_eq!(tree(&root), before);
}
fn run(name: &str, mode: &str) {
    const CHILD: &str = "POLARIS_M3_MANAGER_CHILD";
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os(CHILD).is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_M3_MANAGER_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_M3_MANAGER_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("m3-production-manager-")
        .tempdir_in(base)
        .unwrap()
        .keep();
    for phase in if mode == "restart" {
        vec!["write", "read"]
    } else {
        vec!["write"]
    } {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env(CHILD, mode)
            .env("POLARIS_M3_MANAGER_FIXTURE", &fixture)
            .env("POLARIS_M3_MANAGER_PHASE", phase)
            .env("HOME", fixture.join("forged-home"))
            .env("USERPROFILE", fixture.join("forged-profile"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        if mode == "restart" && phase == "write" {
            assert_eq!(
                out.status.code(),
                Some(37),
                "{stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(stdout.contains("manager durable before exit"));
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
            run(stringify!($name), $mode);
        }
    };
}
case!(windows_manager_production_requires_real_entry, "unadmitted");
case!(windows_manager_production_restart_cas_and_lock, "restart");
case!(windows_manager_production_family_index, "family");
case!(
    windows_manager_production_foreign_family_creates_nothing,
    "foreign_family"
);
case!(
    windows_manager_production_missing_index_lock_is_not_repaired,
    "missing_index_lock"
);
case!(
    windows_manager_production_private_foreign_leaf_creates_nothing,
    "foreign_file"
);
case!(
    windows_manager_production_invalid_family_creates_nothing,
    "invalid_family"
);
case!(
    windows_manager_production_corrupt_state_preserves_bytes,
    "corrupt"
);
case!(
    windows_manager_production_missing_owner_is_not_repaired,
    "missing_owner"
);
case!(
    windows_manager_production_foreign_leaf_preserves_bytes,
    "foreign_leaf"
);
case!(
    windows_manager_production_bad_index_creates_nothing,
    "bad_index"
);
case!(
    windows_manager_production_loose_root_creates_nothing,
    "loose"
);
case!(windows_manager_production_torn_tail_recovers, "torn");
