//! Production-library tests: no cfg(test) owner or injected entry verifier.
#![cfg(windows)]

use polaris_auth::protection::WindowsPrivateRoot;
use polaris_core::project_mutation::{ProjectMutationError, ProjectMutationOwnerV1};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let project = fixture.join("project");
    let data = fixture.join("data");
    if mode == "unadmitted" {
        assert!(ProjectMutationOwnerV1::for_project(&project).is_err());
        assert!(!data.exists());
        assert!(ProjectMutationOwnerV1::for_project(&fixture.join("missing")).is_err());
        return;
    }
    // The host auth root is inspected and pinned only. Refuse if absent so
    // entry setup cannot create any state outside the approved fixture.
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host_root = WindowsPrivateRoot::open_existing(&home.join(".polaris"))
        .expect("the existing admitted host root must already be private");
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    match mode {
        "restart" => {
            let owner = ProjectMutationOwnerV1::for_project(&project).unwrap();
            let lease = owner.try_mutation().unwrap();
            let expected = data
                .join("state")
                .join(polaris_core::project::project_id(
                    &project.canonicalize().unwrap(),
                ))
                .join("rewind-workspace");
            assert_eq!(lease.store_root(), expected);
            assert_eq!(
                WindowsPrivateRoot::open_existing(&expected)
                    .unwrap()
                    .identity(),
                lease.windows_store_identity()
            );
            let receipt = fixture.join("full-id.json");
            if phase == "write" {
                fs::write(
                    &receipt,
                    serde_json::to_vec(&lease.windows_store_identity()).unwrap(),
                )
                .unwrap();
            } else {
                let before: polaris_auth::protection::WindowsFileIdentity =
                    serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
                assert_eq!(before, lease.windows_store_identity());
            }
            drop(lease);
            let next = ProjectMutationOwnerV1::for_project(&project).unwrap();
            let activity = next.try_activity().unwrap();
            assert_eq!(
                WindowsPrivateRoot::open_existing(&expected)
                    .unwrap()
                    .identity(),
                activity.windows_store_identity()
            );
            assert_eq!(fs::read(expected.join("writer.lease")).unwrap(), b"");
        }
        "exclusion" => {
            let first = ProjectMutationOwnerV1::for_project(&project).unwrap();
            let second = ProjectMutationOwnerV1::for_project(&project).unwrap();
            let one = first.try_activity().unwrap();
            let two = second.try_activity().unwrap();
            assert!(matches!(
                first.try_mutation(),
                Err(ProjectMutationError::Busy)
            ));
            assert_eq!(one.windows_store_identity(), two.windows_store_identity());
            drop(one);
            assert!(matches!(
                second.try_mutation(),
                Err(ProjectMutationError::Busy)
            ));
            drop(two);
            let mutation = first.try_mutation().unwrap();
            assert!(matches!(
                second.try_activity(),
                Err(ProjectMutationError::Busy)
            ));
            assert!(matches!(
                second.try_mutation(),
                Err(ProjectMutationError::Busy)
            ));
            drop(first);
            assert!(matches!(
                second.try_mutation(),
                Err(ProjectMutationError::Busy)
            ));
            drop(mutation);
            second.try_mutation().unwrap();
        }
        "foreign" => {
            let other_project = fixture.join("other-project");
            fs::create_dir_all(other_project.join(".git")).unwrap();
            let first = ProjectMutationOwnerV1::for_project(&project).unwrap();
            let second = ProjectMutationOwnerV1::for_project(&other_project).unwrap();
            let one = first.try_mutation().unwrap();
            let two = second.try_mutation().unwrap();
            assert_ne!(one.store_root(), two.store_root());
            assert_ne!(one.windows_store_identity(), two.windows_store_identity());
        }
        "loose_data" | "loose_state" => {
            let loose = if mode == "loose_data" {
                fs::create_dir(&data).unwrap();
                data.clone()
            } else {
                WindowsPrivateRoot::create_new(&data).unwrap();
                let path = data.join("state");
                fs::create_dir(&path).unwrap();
                path
            };
            fs::write(loose.join("retained.bin"), b"retained\0\xff").unwrap();
            assert!(WindowsPrivateRoot::open_existing(&loose).is_err());
            assert!(ProjectMutationOwnerV1::for_project(&project).is_err());
            assert!(WindowsPrivateRoot::open_existing(&loose).is_err());
            assert_eq!(
                fs::read(loose.join("retained.bin")).unwrap(),
                b"retained\0\xff"
            );
            assert_eq!(fs::read_dir(loose).unwrap().count(), 1);
        }
        "invalid_project" => {
            let spelling = format!("{}\\.", project.display());
            assert!(ProjectMutationOwnerV1::for_project(Path::new(&spelling)).is_err());
            assert!(!data.exists());
            let file = fixture.join("retained.bin");
            fs::write(&file, b"unchanged").unwrap();
            assert!(ProjectMutationOwnerV1::for_project(&file).is_err());
            assert_eq!(fs::read(file).unwrap(), b"unchanged");
            assert!(!data.exists());
        }
        "pinned" => {
            let owner = ProjectMutationOwnerV1::for_project(&project).unwrap();
            let lease = owner.try_mutation().unwrap();
            assert!(fs::rename(&project, fixture.join("moved-project")).is_err());
            assert!(fs::rename(&data, fixture.join("moved-data")).is_err());
            assert!(fs::rename(lease.store_root(), fixture.join("moved-lock-root")).is_err());
            assert!(project.is_dir());
            assert!(data.is_dir());
            drop(lease);
            owner.try_activity().unwrap();
        }
        _ => panic!("unknown production fixture mode"),
    }
}

fn run_case(name: &str, mode: &str) {
    const CHILD: &str = "POLARIS_M3_LEASE_CHILD";
    let allowed = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT")
            .expect("explicit native fixture root"),
    );
    if std::env::var_os(CHILD).is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_M3_LEASE_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(allowed.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_M3_LEASE_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("m3-production-lease-")
        .tempdir_in(allowed)
        .unwrap();
    fs::create_dir_all(fixture.path().join("project/.git")).unwrap();
    let phases = if mode == "restart" {
        vec!["write", "read"]
    } else {
        vec!["once"]
    };
    for phase in phases {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1"])
            .env(CHILD, mode)
            .env("POLARIS_M3_LEASE_FIXTURE", fixture.path())
            .env("POLARIS_M3_LEASE_PHASE", phase)
            .env("POLARIS_DATA_DIR", fixture.path().join("data"))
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
    windows_m3_project_production_refuses_without_entry,
    "unadmitted"
);
native_case!(
    windows_m3_project_production_creates_private_state_and_restarts,
    "restart"
);
native_case!(
    windows_m3_project_production_shared_exclusive_and_drop,
    "exclusion"
);
native_case!(
    windows_m3_project_production_distinct_project_identity,
    "foreign"
);
native_case!(
    windows_m3_project_production_preserves_loose_data,
    "loose_data"
);
native_case!(
    windows_m3_project_production_preserves_loose_state,
    "loose_state"
);
native_case!(
    windows_m3_project_production_rejects_raw_alias_before_creation,
    "invalid_project"
);
native_case!(
    windows_m3_project_production_pins_project_and_store,
    "pinned"
);
