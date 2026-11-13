//! Production ordinary admission: inspect existing records with actual EX/SH.
#![cfg(windows)]
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    management_effect::*,
    project_mutation::{ProjectMutationError, ProjectMutationLeaseV1, ProjectMutationOwnerV1},
    sync::composite::{C10CompositeBlockerV1 as Blocker, C10CompositeErrorV1 as Error},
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

fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, path: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for item in fs::read_dir(path).unwrap() {
            let p = item.unwrap().path();
            if p.is_dir() {
                out.insert(p.strip_prefix(root).unwrap().into(), None);
                walk(root, &p, out);
            } else {
                let bytes = if fs::metadata(&p).unwrap().len() == 0 {
                    vec![]
                } else {
                    fs::read(&p).unwrap()
                };
                out.insert(p.strip_prefix(root).unwrap().into(), Some(bytes));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}
fn prepare(
    store: &ManagementEffectStoreV1,
    lease: &ProjectMutationLeaseV1,
) -> PreparedManagementEffectV1 {
    let request = PrepareManagementEffectV1 {
        operation_id: "00000000000000000000000000000001".parse().unwrap(),
        inventory: ManagementInventoryIdV1::parse("D23").unwrap(),
        scope: ManagementEffectScopeV1 {
            project: store.project_scope_hash(),
            session: Some(ManagementEffectHashV1::digest(b"session")),
            generation: 1,
            revision: 1,
            permission: ManagementPermissionScopeV1::LocalSession,
            account_binding: None,
        },
        request_hash: ManagementEffectHashV1::digest(b"cancel operation"),
        rewind: ManagementRewindDispositionV1::IrreversibleLocal,
    };
    match store
        .prepare(lease, store.cursor().unwrap(), request)
        .unwrap()
    {
        PrepareManagementEffectOutcomeV1::Prepared(value) => value,
        _ => panic!("new prepare"),
    }
}
fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let project = fixture.join("project");
    let state = fixture
        .join("data")
        .join("state")
        .join(polaris_core::project::project_id(
            &project.canonicalize().unwrap(),
        ));
    if mode == "entry" && phase == "read" {
        let before = tree(fixture);
        assert!(Blocker::inspect_readonly(&project, &state).is_err());
        assert_eq!(tree(fixture), before);
        return;
    }
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    if phase == "read" {
        let before = tree(fixture);
        assert!(
            Blocker::inspect_readonly(&project, &state)
                .unwrap()
                .is_none()
        );
        assert_eq!(tree(fixture), before);
        return;
    }
    let owner = ProjectMutationOwnerV1::for_project(&project).unwrap();
    let ex = owner.try_mutation().unwrap();
    assert_eq!(ex.store_root().parent().unwrap(), state);
    if mode == "absence" {
        let before = tree(fixture);
        assert!(
            Blocker::inspect_with_mutation(&project, &state, &ex)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            Blocker::inspect_readonly(&project, &state),
            Err(Error::Busy)
        ));
        drop(ex);
        let sh = owner.try_activity().unwrap();
        assert!(
            Blocker::inspect_with_activity(&project, &state, &sh)
                .unwrap()
                .is_none()
        );
        assert!(
            Blocker::inspect_readonly(&project, &state)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            owner.try_mutation(),
            Err(ProjectMutationError::Busy)
        ));
        assert_eq!(tree(fixture), before);
        assert!(!state.join("management-effects-v1").exists());
        return;
    }
    if mode == "namespace_dir" || mode == "namespace_file" {
        let root = WindowsFamilyDirectory::open_existing(&state).unwrap();
        let mut file = if mode == "namespace_dir" {
            root.child("SYNC".as_ref(), true)
                .unwrap()
                .open_file("retained".as_ref(), true, true)
                .unwrap()
        } else {
            root.open_file("APPLY-INTENTS-V1".as_ref(), true, true)
                .unwrap()
        };
        file.write_all(b"retained namespace bytes").unwrap();
        file.sync_all().unwrap();
        drop(file);
        let before = tree(fixture);
        assert!(matches!(
            Blocker::inspect_with_mutation(&project, &state, &ex),
            Err(Error::Blocked)
        ));
        drop(ex);
        let sh = owner.try_activity().unwrap();
        assert!(matches!(
            Blocker::inspect_with_activity(&project, &state, &sh),
            Err(Error::Blocked)
        ));
        assert!(matches!(
            Blocker::inspect_readonly(&project, &state),
            Err(Error::Blocked)
        ));
        assert_eq!(tree(fixture), before);
        return;
    }
    if mode == "binding" {
        let other = fixture.join("other-project");
        fs::create_dir_all(other.join(".git")).unwrap();
        let wrong_state = fixture.join("wrong-state");
        WindowsPrivateRoot::create_new(&wrong_state).unwrap();
        let before = tree(fixture);
        assert!(Blocker::inspect_with_mutation(&other, &state, &ex).is_err());
        assert!(Blocker::inspect_with_mutation(&project, &wrong_state, &ex).is_err());
        assert_eq!(tree(fixture), before);
        drop(ex);
        let foreign_owner = ProjectMutationOwnerV1::for_project(&other).unwrap();
        let foreign = foreign_owner.try_activity().unwrap();
        let before = tree(fixture);
        assert!(Blocker::inspect_with_activity(&project, &state, &foreign).is_err());
        assert_eq!(tree(fixture), before);
        let sh = owner.try_activity().unwrap();
        let other_data = fixture.join("other-data");
        WindowsPrivateRoot::create_new(&other_data).unwrap();
        let before = tree(fixture);
        unsafe {
            std::env::set_var("POLARIS_DATA_DIR", other_data);
        }
        assert!(Blocker::inspect_with_activity(&project, &state, &sh).is_err());
        assert_eq!(tree(fixture), before);
        return;
    }
    if mode == "missing_writer" {
        drop(ex);
        drop(owner);
        fs::remove_file(state.join("rewind-workspace/writer.lease")).unwrap();
        let before = tree(fixture);
        assert!(Blocker::inspect_readonly(&project, &state).is_err());
        assert_eq!(tree(fixture), before);
        return;
    }
    let store = ManagementEffectStoreV1::open(&project, &ex).unwrap();
    if mode == "corrupt" || mode == "missing_lock" {
        drop(ex);
        if mode == "corrupt" {
            fs::write(
                state.join("management-effects-v1/journal.v1.jsonl"),
                b"{torn",
            )
            .unwrap();
        } else {
            fs::remove_file(state.join("management-effects-v1/owner.lock")).unwrap();
        }
        let sh = owner.try_activity().unwrap();
        let before = tree(fixture);
        assert!(Blocker::inspect_with_activity(&project, &state, &sh).is_err());
        assert!(Blocker::inspect_readonly(&project, &state).is_err());
        assert_eq!(tree(fixture), before);
        return;
    }
    let prepared = prepare(&store, &ex);
    let before = tree(fixture);
    assert!(
        Blocker::inspect_with_mutation(&project, &state, &ex)
            .unwrap()
            .is_some()
    );
    assert!(matches!(
        Blocker::require_clear_with_mutation(&project, &state, &ex),
        Err(Error::Blocked)
    ));
    assert_eq!(tree(fixture), before);
    drop(ex);
    let sh = owner.try_activity().unwrap();
    assert!(
        Blocker::inspect_with_activity(&project, &state, &sh)
            .unwrap()
            .is_some()
    );
    assert!(
        Blocker::inspect_readonly(&project, &state)
            .unwrap()
            .is_some()
    );
    assert_eq!(tree(fixture), before);
    drop(sh);
    let ex = owner.try_mutation().unwrap();
    let started = store.start(&ex, &prepared).unwrap();
    store
        .complete_started(&ex, &started, ManagementEffectHashV1::digest(b"receipt"))
        .unwrap();
    Blocker::require_clear_with_mutation(&project, &state, &ex).unwrap();
    if mode == "restart" || mode == "entry" {
        println!("composite terminal durable before exit");
        std::io::stdout().flush().unwrap();
        std::process::exit(37);
    }
    drop(ex);
    let before = tree(fixture);
    let sh = owner.try_activity().unwrap();
    assert!(
        Blocker::inspect_with_activity(&project, &state, &sh)
            .unwrap()
            .is_none()
    );
    assert!(
        Blocker::inspect_readonly(&project, &state)
            .unwrap()
            .is_none()
    );
    assert_eq!(tree(fixture), before);
}
fn run(name: &str, mode: &str) {
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os("POLARIS_COMPOSITE_CHILD").is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_COMPOSITE_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_COMPOSITE_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("production-composite-")
        .tempdir_in(base)
        .unwrap()
        .keep();
    fs::create_dir_all(fixture.join("project/.git")).unwrap();
    for phase in if mode == "restart" || mode == "entry" {
        vec!["write", "read"]
    } else {
        vec!["write"]
    } {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env("POLARIS_COMPOSITE_CHILD", mode)
            .env("POLARIS_COMPOSITE_FIXTURE", &fixture)
            .env("POLARIS_COMPOSITE_PHASE", phase)
            .env("POLARIS_DATA_DIR", fixture.join("data"))
            .env("HOME", fixture.join("fake-home"))
            .env("USERPROFILE", fixture.join("fake-profile"))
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
            assert!(stdout.contains("composite terminal durable before exit"));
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
case!(
    windows_composite_production_absent_ex_sh_readonly,
    "absence"
);
case!(
    windows_composite_production_terminal_and_unresolved,
    "terminal"
);
case!(windows_composite_production_corrupt_no_repair, "corrupt");
case!(
    windows_composite_production_missing_lock_no_repair,
    "missing_lock"
);
case!(
    windows_composite_production_namespace_directory,
    "namespace_dir"
);
case!(
    windows_composite_production_namespace_file,
    "namespace_file"
);
case!(windows_composite_production_binding, "binding");
case!(
    windows_composite_production_missing_writer_no_creation,
    "missing_writer"
);
case!(windows_composite_production_restart, "restart");
case!(windows_composite_production_requires_real_entry, "entry");
