//! Production-library management records with actual entry and native leases.
#![cfg(windows)]

use polaris_auth::protection::WindowsPrivateRoot;
use polaris_core::{
    management_effect::*,
    project_mutation::{ProjectMutationError, ProjectMutationOwnerV1},
};
use std::{
    fs,
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

fn request(
    store: &ManagementEffectStoreV1,
    number: u128,
    inventory: &str,
) -> PrepareManagementEffectV1 {
    PrepareManagementEffectV1 {
        operation_id: format!("{number:032x}").parse().unwrap(),
        inventory: ManagementInventoryIdV1::parse(inventory).unwrap(),
        scope: ManagementEffectScopeV1 {
            project: store.project_scope_hash(),
            session: Some(ManagementEffectHashV1::digest(b"fixture-session")),
            generation: 1,
            revision: 1,
            permission: ManagementPermissionScopeV1::LocalSession,
            account_binding: None,
        },
        request_hash: ManagementEffectHashV1::digest(format!("request-{number}").as_bytes()),
        rewind: ManagementRewindDispositionV1::IrreversibleLocal,
    }
}

fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let project = fixture.join("project");
    let data = fixture.join("data");
    if mode == "unadmitted" {
        let _private = WindowsPrivateRoot::create_new(&data).unwrap();
        assert!(ProjectMutationOwnerV1::for_project(&project).is_err());
        assert!(fs::read_dir(data).unwrap().next().is_none());
        return;
    }
    // Existing host metadata only: never create auth state outside the fixture.
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    let owner = ProjectMutationOwnerV1::for_project(&project).unwrap();
    let lease = owner.try_mutation().unwrap();
    let state = lease.store_root().parent().unwrap().to_owned();
    let journal = state.join("management-effects-v1/journal.v1.jsonl");
    let store = ManagementEffectStoreV1::open(&project, &lease).unwrap();
    if mode == "restart" && phase == "read" {
        let receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(fixture.join("receipt.json")).unwrap()).unwrap();
        let original: PrepareManagementEffectV1 =
            serde_json::from_value(receipt["request"].clone()).unwrap();
        let recovered = store.effect(original.operation_id).unwrap().unwrap();
        assert_eq!(recovered.request, original);
        assert!(matches!(
            recovered.state,
            ManagementEffectStateV1::OutcomeUnknown {
                reason: ManagementUnknownReasonV1::ProcessRestart
            }
        ));
        assert_eq!(
            store
                .effect(original.operation_id)
                .unwrap()
                .unwrap()
                .last_sequence,
            receipt["sequence"].as_u64().unwrap() + 1
        );
        assert!(
            fs::read(&journal)
                .unwrap()
                .starts_with(&fs::read(fixture.join("prefix.bin")).unwrap())
        );
        let unknown = store
            .unknown_effect(original.operation_id)
            .unwrap()
            .unwrap();
        store
            .reconcile_abandon(
                &lease,
                &unknown,
                ManagementEffectHashV1::digest(b"verified no redispatch"),
            )
            .unwrap();
        return;
    }
    drop(lease);
    let activity = owner.try_activity().unwrap();
    assert!(matches!(
        owner.try_mutation(),
        Err(ProjectMutationError::Busy)
    ));
    if mode == "foreign" {
        let other = fixture.join("other-project");
        fs::create_dir_all(other.join(".git")).unwrap();
        let other_owner = ProjectMutationOwnerV1::for_project(&other).unwrap();
        let wrong = other_owner.try_activity().unwrap();
        let before = fs::read(&journal).unwrap();
        assert!(matches!(
            store.prepare_runtime(&wrong, store.cursor().unwrap(), request(&store, 1, "D24")),
            Err(ManagementEffectStoreError::WrongProjectLease)
        ));
        assert_eq!(fs::read(journal).unwrap(), before);
        return;
    }
    let original = request(&store, 1, if mode == "restart" { "D23" } else { "D24" });
    let PrepareManagementEffectOutcomeV1::Prepared(prepared) = store
        .prepare_runtime(&activity, store.cursor().unwrap(), original.clone())
        .unwrap()
    else {
        panic!("new runtime effect");
    };
    if mode == "restart" {
        store.start_runtime(&activity, &prepared).unwrap();
        fs::write(fixture.join("prefix.bin"), fs::read(&journal).unwrap()).unwrap();
        fs::write(
            fixture.join("receipt.json"),
            serde_json::to_vec(&serde_json::json!({
                "request": original, "sequence": store.effect(original.operation_id).unwrap().unwrap().last_sequence
            }))
            .unwrap(),
        )
        .unwrap();
        println!("native effect durable before abrupt process exit");
        std::io::stdout().flush().unwrap();
        std::process::exit(37);
    }
    store
        .deny_runtime(&activity, &prepared, ManagementDenialReasonV1::UserDeclined)
        .unwrap();
    let before = fs::read(&journal).unwrap();
    assert!(store.start_runtime(&activity, &prepared).is_err());
    assert_eq!(fs::read(&journal).unwrap(), before);
    let PrepareManagementEffectOutcomeV1::Prepared(cancel) = store
        .prepare_runtime(
            &activity,
            store.cursor().unwrap(),
            request(&store, 2, "D23"),
        )
        .unwrap()
    else {
        panic!("new cancellation")
    };
    let started = store.start_runtime(&activity, &cancel).unwrap();
    store
        .complete_started_runtime(
            &activity,
            &started,
            ManagementEffectHashV1::digest(b"cancelled child is gone"),
        )
        .unwrap();
    let before = fs::read(&journal).unwrap();
    store
        .complete_started_runtime(
            &activity,
            &started,
            ManagementEffectHashV1::digest(b"cancelled child is gone"),
        )
        .unwrap();
    assert_eq!(fs::read(&journal).unwrap(), before);
    drop(activity);
    let lease = owner.try_mutation().unwrap();
    let reopened = ManagementEffectStoreV1::open(&project, &lease).unwrap();
    assert_eq!(reopened.effects().unwrap().len(), 2);
    assert_eq!(reopened.cursor().unwrap(), store.cursor().unwrap());
}

fn run_case(name: &str, mode: &str) {
    const CHILD: &str = "POLARIS_M3_RUNTIME_CHILD";
    let allowed = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os(CHILD).is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_M3_RUNTIME_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(allowed.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_M3_RUNTIME_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("m3-production-runtime-")
        .tempdir_in(allowed)
        .unwrap()
        .keep();
    fs::create_dir_all(fixture.as_path().join("project/.git")).unwrap();
    for phase in if mode == "restart" {
        vec!["write", "read"]
    } else {
        vec!["once"]
    } {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env(CHILD, mode)
            .env("POLARIS_M3_RUNTIME_FIXTURE", fixture.as_path())
            .env("POLARIS_M3_RUNTIME_PHASE", phase)
            .env("POLARIS_DATA_DIR", fixture.as_path().join("data"))
            .env("HOME", fixture.as_path().join("forged-home"))
            .env("USERPROFILE", fixture.as_path().join("forged-profile"))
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
            assert!(stdout.contains("native effect durable before abrupt process exit"));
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

macro_rules! native_case {
    ($name:ident, $mode:literal) => {
        #[test]
        fn $name() {
            run_case(stringify!($name), $mode);
        }
    };
}
native_case!(
    windows_management_runtime_production_requires_real_entry,
    "unadmitted"
);
native_case!(
    windows_management_runtime_production_approval_and_cancel,
    "lifecycle"
);
native_case!(
    windows_management_runtime_production_abrupt_restart,
    "restart"
);
native_case!(
    windows_management_runtime_production_wrong_activity_preserves_bytes,
    "foreign"
);
