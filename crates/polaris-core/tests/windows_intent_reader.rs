//! Existing canonical evidence read by the production native inspection boundary.
#![cfg(windows)]
use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
use polaris_core::{
    apply_intent::{ApplyIntentEnvelopeV1, CanonicalApplyEvidence, InspectedApplyIntentV1},
    project_mutation::ProjectMutationOwnerV1,
};
use std::{
    fs,
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

fn wire(name: &str) -> Vec<u8> {
    fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/apply-intent-v1-capacity-positive")
            .join(name),
    )
    .unwrap()
}
fn leaf(state: &Path, create: bool) -> (PathBuf, WindowsFamilyDirectory) {
    let zero = ApplyIntentEnvelopeV1::from_canonical_bytes(&wire("generation-00.v1.json")).unwrap();
    let key = zero.descriptor.unwrap().operation_key.as_hex();
    let pin = WindowsFamilyDirectory::open_existing(state).unwrap();
    let root = pin.child("apply-intents-v1".as_ref(), create).unwrap();
    if create {
        for name in ["active", "archive", "staging"] {
            root.child(name.as_ref(), true).unwrap();
        }
    }
    let directory = root
        .child("active".as_ref(), false)
        .unwrap()
        .child(key.as_ref(), create)
        .unwrap();
    (state.join("apply-intents-v1/active").join(key), directory)
}
fn scenario(mode: &str, phase: &str, fixture: &Path) {
    let home = polaris_tools::account_home::trusted_user_home().unwrap();
    let _host = WindowsPrivateRoot::open_existing(&home.join(".polaris")).unwrap();
    let _entry = polaris_mcp::entry_gate::install_current_entry().unwrap();
    let project = fixture.join("project");
    let owner = ProjectMutationOwnerV1::for_project(&project).unwrap();
    let lease = owner.try_mutation().unwrap();
    let state = lease.store_root().parent().unwrap();
    if phase == "write" {
        assert!(
            InspectedApplyIntentV1::inspect_active_windows(state, &lease)
                .unwrap()
                .is_none()
        );
        assert!(!state.join("apply-intents-v1").exists());
        let (_, directory) = leaf(state, true);
        for (name, body) in [
            ("request.v1.json", wire("request.v1.json")),
            ("source-before.v1.json", wire("source-before.v1.json")),
            ("g00.v1.json", wire("generation-00.v1.json")),
        ] {
            let mut file = directory.open_file(name.as_ref(), true, true).unwrap();
            file.write_all(&body).unwrap();
            file.sync_all().unwrap();
        }
        directory.sync_all().unwrap();
        fs::write(
            fixture.join("native-id.json"),
            serde_json::to_vec(&directory.identity()).unwrap(),
        )
        .unwrap();
    }
    let (path, directory) = leaf(state, false);
    let identity: polaris_auth::protection::WindowsFileIdentity =
        serde_json::from_slice(&fs::read(fixture.join("native-id.json")).unwrap()).unwrap();
    assert_eq!(directory.identity(), identity);
    let inspected = InspectedApplyIntentV1::inspect_active_windows(state, &lease)
        .unwrap()
        .unwrap();
    assert_eq!(
        inspected.request.canonical_bytes().unwrap(),
        wire("request.v1.json")
    );
    assert_eq!(
        inspected.generations[0].canonical_bytes().unwrap(),
        wire("generation-00.v1.json")
    );
    inspected.verify_windows_snapshot().unwrap();
    if mode == "tamper" {
        let mut changed = inspected.clone();
        changed.pending_generation = Some(vec![1]);
        assert!(changed.verify_windows_snapshot().is_err());
        inspected.verify_windows_snapshot().unwrap();
        fs::write(path.join("g00.v1.json"), b"{partial").unwrap();
        assert!(inspected.verify_windows_snapshot().is_err());
        assert!(InspectedApplyIntentV1::inspect_active_windows(state, &lease).is_err());
        assert_eq!(fs::read(path.join("g00.v1.json")).unwrap(), b"{partial");
    }
}
fn run_case(name: &str, mode: &str) {
    const CHILD: &str = "POLARIS_M3_INTENT_CHILD";
    let base = PathBuf::from(
        std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT").expect("explicit fixture root"),
    );
    if std::env::var_os(CHILD).is_some() {
        let fixture = PathBuf::from(std::env::var_os("POLARIS_M3_INTENT_FIXTURE").unwrap());
        assert!(
            fixture
                .canonicalize()
                .unwrap()
                .starts_with(base.canonicalize().unwrap())
        );
        scenario(
            mode,
            &std::env::var("POLARIS_M3_INTENT_PHASE").unwrap(),
            &fixture,
        );
        return;
    }
    let fixture = tempfile::Builder::new()
        .prefix("m3-production-intent-")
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
            .args(["--exact", name, "--test-threads=1"])
            .env(CHILD, mode)
            .env("POLARIS_M3_INTENT_FIXTURE", &fixture)
            .env("POLARIS_M3_INTENT_PHASE", phase)
            .env("POLARIS_DATA_DIR", fixture.join("data"))
            .env("HOME", fixture.join("forged-home"))
            .env("USERPROFILE", fixture.join("forged-profile"))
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
#[test]
fn windows_intent_reader_production_canonical_restart() {
    run_case(
        "windows_intent_reader_production_canonical_restart",
        "restart",
    );
}
#[test]
fn windows_intent_reader_production_detects_view_and_file_changes() {
    run_case(
        "windows_intent_reader_production_detects_view_and_file_changes",
        "tamper",
    );
}
