//! Explicit disposable native phases. No fixture capability is exported by a
//! production build. The helper wire is exercised against the real product PE.
use super::*;
use crate::windows::{
    self, HelperLaunch, HostHelperGuard,
    grants::{
        GrantJournal, GrantState,
        live_tests::{
            ObservedProcess, dead, fixture_descriptor, fixture_latched, fixture_restored,
            fixture_runtime_refs, fixture_unlatched_admissible, observe,
        },
    },
    profiles::{
        ProfileLedger,
        tests::{TestManifest, grant_fixture_bindings, helper_fixture},
    },
};
use crate::{ControlledEnd, ControlledOutcome, SandboxPolicy};
use polaris_auth::protection::WindowsPrivateRoot;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    ffi::OsStr,
    fs,
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle};

thread_local! {
    static STOP_PROBE: RefCell<Option<Option<ObservedProcess>>> = const { RefCell::new(None) };
}
struct StopProbe;
impl StopProbe {
    fn arm() -> Self {
        STOP_PROBE.with(|cell| assert!(cell.replace(Some(None)).is_none()));
        Self
    }
    fn observed() -> ObservedProcess {
        STOP_PROBE.with(|cell| {
            cell.borrow()
                .as_ref()
                .and_then(Clone::clone)
                .expect("live helper not observed")
        })
    }
}
impl Drop for StopProbe {
    fn drop(&mut self) {
        STOP_PROBE.with(|cell| {
            cell.replace(None);
        });
    }
}
pub(in crate::windows) fn retain_stdin(
    input: &impl AsRawHandle,
    pid: u32,
) -> io::Result<Option<OwnedHandle>> {
    if !STOP_PROBE.with(|cell| cell.borrow().is_some()) {
        return Ok(None);
    }
    let mut duplicate = null_mut();
    let process = unsafe { GetCurrentProcess() };
    if unsafe {
        DuplicateHandle(
            process,
            input.as_raw_handle(),
            process,
            &mut duplicate,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let duplicate = unsafe { OwnedHandle::from_raw_handle(duplicate) };
    STOP_PROBE.with(|cell| {
        cell.replace(Some(Some(observe(pid))));
    });
    Ok(Some(duplicate))
}
#[test]
fn windows_helper_native_unit_stdin_hook_is_inactive_without_explicit_probe() {
    STOP_PROBE.with(|cell| assert!(cell.borrow().is_none()));
    let probe = StopProbe::arm();
    STOP_PROBE.with(|cell| assert!(matches!(*cell.borrow(), Some(None))));
    drop(probe);
    STOP_PROBE.with(|cell| assert!(cell.borrow().is_none()));
}
fn save(m: &TestManifest, name: &str, value: &impl Serialize) {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(m.fixture_root.join(name))
        .unwrap();
    file.write_all(&serde_json::to_vec_pretty(value).unwrap())
        .unwrap();
    file.sync_all().unwrap();
}
fn journal(m: &TestManifest) -> GrantJournal {
    GrantJournal::open(&m.fixture_root.join("state")).unwrap()
}
fn leaf(m: &TestManifest) -> PathBuf {
    m.fixture_root.join("helper-image")
}
fn source() -> HelperImage {
    let path = std::env::var_os("POLARIS_WINDOWS_HELPER_BINARY")
        .expect("frozen real product helper required");
    HelperImage::inspect(Path::new(&path)).unwrap()
}
struct StageGuard {
    image: Arc<HelperImage>,
    state: WindowsPrivateRoot,
}
impl HostHelperGuard for StageGuard {
    fn verify(&self) -> io::Result<()> {
        self.state.revalidate().map_err(protected)?;
        self.image.verify_stage(self.state.directory())
    }
}
fn stage(m: &TestManifest) -> Arc<StageGuard> {
    let image = Arc::new(HelperImage::inspect(&leaf(m).join("polaris-helper.exe")).unwrap());
    assert_eq!(image.proof().sha256, source().proof().sha256);
    let result = Arc::new(StageGuard {
        image,
        state: WindowsPrivateRoot::open_existing(&m.fixture_root.join("state")).unwrap(),
    });
    result.verify().unwrap();
    result
}
fn permit(m: &TestManifest, profile: &BoundProfile) -> crate::windows::grants::ExecutionPermit {
    let mut grants = journal(m);
    let project = grants.ensure_project(profile).unwrap();
    let helper = grants
        .ensure_readable(
            profile,
            &WindowsPinnedDirectory::open_existing(&leaf(m)).unwrap(),
        )
        .unwrap();
    let permit = grants
        .prepare_execution(profile, &[project, helper])
        .unwrap();
    permit
        .require_readable_root(&WindowsPinnedDirectory::open_existing(&leaf(m)).unwrap())
        .unwrap();
    permit
}
fn request(context: &HelperContext, operation: Value) -> Value {
    json!({"version":1,"id":"a".repeat(32),"context":context,"operation":operation})
}
fn complete(output: &ControlledOutcome) {
    assert!(
        output.pending.is_none()
            && output.problem.is_none()
            && output.stdout_eof
            && output.stderr_eof
            && !output.stdout_truncated
            && !output.stderr_truncated,
        "{output:?}"
    );
}
fn dispatch(
    m: &TestManifest,
    profile: &BoundProfile,
    request: &Value,
    cancelled: impl FnMut() -> bool,
) -> ControlledOutcome {
    let guard = stage(m);
    let permit = permit(m, profile);
    let mode = match profile.mode() {
        ProfileMode::ReadOnly => SandboxMode::ReadOnly,
        ProfileMode::WorkspaceWrite => SandboxMode::WorkspaceWrite,
    };
    let roots = if mode == SandboxMode::WorkspaceWrite {
        vec![m.root_a.clone()]
    } else {
        vec![]
    };
    let policy = SandboxPolicy::new(mode, &roots).unwrap();
    windows::run_helper_controlled(
        HelperLaunch {
            image: guard.image.clone(),
            root: profile.root().clone(),
            owner: guard,
        },
        Some(&permit),
        &policy,
        &request.to_string(),
        cancelled,
        || true,
    )
    .unwrap()
}
fn invoke(m: &TestManifest, profile: &BoundProfile, operation: Value) -> Value {
    let guard = stage(m);
    let context = HelperContext::for_profile(profile, &guard.image).unwrap();
    let request = request(&context, operation);
    let start = Instant::now();
    let output = dispatch(m, profile, &request, || {
        start.elapsed() > Duration::from_secs(15)
    });
    complete(&output);
    assert_eq!(output.end, ControlledEnd::Exited, "{output:?}");
    assert!(output.status.is_some_and(|s| s.success()), "{output:?}");
    assert!(output.stdout.len() <= 256 * 1024);
    let reply: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(reply.as_object().unwrap().len(), 3);
    assert_eq!(reply["version"], 1);
    assert_eq!(reply["id"], request["id"]);
    reply["outcome"].clone()
}
fn write(path: &Path, content: &str) -> Value {
    json!({"kind":"write","path":path,"content":content})
}
fn read(path: &Path) -> Value {
    json!({"kind":"read","path":path,"offset":0,"limit":10})
}
fn text(outcome: &Value) {
    assert_eq!(outcome["status"], "text", "{outcome}");
    assert!(outcome["text"].is_string());
}
fn setup(m: &TestManifest, profiles: &mut ProfileLedger) {
    let parent = WindowsPinnedDirectory::open_existing(&m.fixture_root).unwrap();
    let directory = WindowsPrivateRoot::create_child(&parent, OsStr::new("helper-image")).unwrap();
    let source = source();
    let mut file = directory
        .create_inheriting_staged_file(OsStr::new("polaris-helper.exe"))
        .unwrap();
    file.write_all(&source.stage_bytes().unwrap()).unwrap();
    file.flush().unwrap();
    drop(file);
    fs::write(m.root_b.join("outside.txt"), "outside unchanged").unwrap();
    // Stage 8 must exercise the first recorded 0 -> 1 SE_DACL_AUTO_INHERITED
    // transition on both the project root and the helper image directory.
    assert!(fixture_unlatched_admissible(
        &WindowsPinnedDirectory::open_existing(&m.root_a).unwrap()
    ));
    assert!(fixture_unlatched_admissible(directory.directory()));
    save(
        m,
        "helper-baseline.json",
        &json!({"root":fixture_descriptor(&WindowsPinnedDirectory::open_existing(&m.root_a).unwrap()),"image":fixture_descriptor(directory.directory()),"source_sha256":source.proof().sha256}),
    );
    drop(profiles.ensure(&m.root_a, ProfileMode::ReadOnly).unwrap());
    drop(
        profiles
            .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
            .unwrap(),
    );
    save(
        m,
        "helper-setup.json",
        &json!({"owned_profiles_created":2,"maximum_unique_profiles":4,"product_helper_staged":true}),
    );
}
fn roundtrip(m: &TestManifest, profiles: &mut ProfileLedger) {
    let profile = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    let path = m.root_a.join("source.txt");
    text(&invoke(m, &profile, write(&path, "日本語\n")));
    // The first project MODIFY and helper-image RX grants were the first
    // recorded writes on both roots: each latched SE_DACL_AUTO_INHERITED.
    let grants = journal(m);
    assert!(fixture_latched(
        &grants,
        &WindowsPinnedDirectory::open_existing(&m.root_a).unwrap()
    ));
    assert!(fixture_latched(
        &grants,
        &WindowsPinnedDirectory::open_existing(&leaf(m)).unwrap()
    ));
    drop(grants);
    let output = invoke(m, &profile, read(&path));
    text(&output);
    assert!(output["text"].as_str().unwrap().contains("日本語"));
    text(&invoke(
        m,
        &profile,
        json!({"kind":"edit","path":path,"old":"日本語","new":"変更"}),
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), "変更\n");
    assert_eq!(
        invoke(
            m,
            &profile,
            json!({"kind":"edit","path":path,"old":"absent","new":"BAD"})
        )["status"],
        "request-error"
    );
    assert_eq!(
        invoke(m, &profile, write(&m.root_b.join("outside.txt"), "BAD"))["status"],
        "refused"
    );
    assert_eq!(
        invoke(m, &profile, read(&m.root_b.join("outside.txt")))["status"],
        "refused"
    );
    drop(profile);
    let profile = profiles.ensure(&m.root_a, ProfileMode::ReadOnly).unwrap();
    text(&invoke(m, &profile, read(&path)));
    assert_eq!(
        invoke(m, &profile, write(&path, "BAD"))["status"],
        "refused"
    );
    assert_eq!(
        invoke(
            m,
            &profile,
            json!({"kind":"edit","path":path,"old":"変更","new":"BAD"})
        )["status"],
        "refused"
    );
    assert_eq!(fs::read_to_string(path).unwrap(), "変更\n");
    assert_eq!(
        fs::read_to_string(m.root_b.join("outside.txt")).unwrap(),
        "outside unchanged"
    );
    save(
        m,
        "helper-roundtrip.json",
        &json!({"product_operations":9,"workspace_read_write_edit":true,"readonly_read":true,"readonly_mutations_refused":2,"outside_operations_refused":2,"typed_request_error":true,"first_grants_latched":{"root":true,"image":true}}),
    );
}
fn spoof(m: &TestManifest, profiles: &mut ProfileLedger) {
    let profile = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    let guard = stage(m);
    let context = HelperContext::for_profile(&profile, &guard.image).unwrap();
    let path = m.root_a.join("spoof-must-not-exist.txt");
    for kind in ["mode", "image", "root", "sid"] {
        let mut forged = context.clone();
        match kind {
            "mode" => forged.mode = SandboxMode::FullAccess,
            "image" => forged.image.sha256[0] ^= 1,
            "root" => {
                let mut identity = serde_json::to_value(forged.root_identity).unwrap();
                identity["file_id"][0] = json!(identity["file_id"][0].as_u64().unwrap() ^ 1);
                forged.root_identity = serde_json::from_value(identity).unwrap();
            }
            "sid" => forged.profile.as_mut().unwrap().sid.push_str("-1"),
            _ => unreachable!(),
        }
        let start = Instant::now();
        let output = dispatch(m, &profile, &request(&forged, write(&path, "BAD")), || {
            start.elapsed() > Duration::from_secs(15)
        });
        complete(&output);
        assert_eq!(output.end, ControlledEnd::Exited);
        assert!(output.status.is_some_and(|s| !s.success()));
        assert!(output.stdout.is_empty());
        assert!(!path.exists());
    }
    let permit = permit(m, &profile);
    let start = Instant::now();
    let output = windows::run_profile_controlled(
        &permit,
        guard.image.path(),
        &["--serve-full-access".into()],
        Some(&request(&context, write(&path, "BAD")).to_string()),
        None,
        || start.elapsed() > Duration::from_secs(15),
        || true,
    )
    .unwrap();
    complete(&output);
    assert_eq!(output.end, ControlledEnd::Exited);
    assert!(output.status.is_some_and(|s| !s.success()));
    assert!(output.stdout.is_empty());
    assert!(!path.exists());
    save(
        m,
        "helper-spoof.json",
        &json!({"forged_contexts_refused":4,"actual_app_full_flag_refused":true,"target_unchanged":true}),
    );
}
fn stop(m: &TestManifest, profiles: &mut ProfileLedger, abort: bool) {
    let profile = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    let guard = stage(m);
    let context = HelperContext::for_profile(&profile, &guard.image).unwrap();
    let _probe = StopProbe::arm();
    let start = Instant::now();
    let mut saved = false;
    let output = dispatch(
        m,
        &profile,
        &request(
            &context,
            write(&m.root_a.join("stop-must-not-exist.txt"), "BAD"),
        ),
        || {
            if start.elapsed() < Duration::from_millis(250) {
                return false;
            }
            if !saved {
                let observed = StopProbe::observed();
                let identity = serde_json::to_value(&observed).unwrap();
                let live = observe(identity["pid"].as_u64().unwrap().try_into().unwrap());
                assert_eq!(serde_json::to_value(live).unwrap(), identity);
                save(
                    m,
                    if abort {
                        "helper-host-observed.json"
                    } else {
                        "helper-cancel-observed.json"
                    },
                    &observed,
                );
                saved = true;
                if abort {
                    std::process::exit(38);
                }
            }
            true
        },
    );
    assert!(!abort, "Host-abort callback not reached: {output:?}");
    complete(&output);
    assert_eq!(output.end, ControlledEnd::Cancelled, "{output:?}");
    assert!(saved);
    dead(&StopProbe::observed());
    assert!(!m.root_a.join("stop-must-not-exist.txt").exists());
    save(
        m,
        "helper-cancel.json",
        &json!({"actual_helper_stop_confirmed":true,"stdin_eof_held_test_pe_only":true,"pending_cleanup":false,"operation_not_applied":true}),
    );
}
fn recover(m: &TestManifest) {
    let observed: ObservedProcess = serde_json::from_slice(
        &fs::read(m.fixture_root.join("helper-host-observed.json")).unwrap(),
    )
    .unwrap();
    dead(&observed);
    let mut grants = journal(m);
    assert!(fixture_runtime_refs(&grants).1 > 0);
    grants.recover_execution_refs().unwrap();
    assert_eq!(fixture_runtime_refs(&grants).1, 0);
    assert!(!m.root_a.join("stop-must-not-exist.txt").exists());
    save(
        m,
        "helper-recover.json",
        &json!({"actual_helper_dead_after_host_exit":true,"all_runtime_refs_closed":true,"operation_not_applied":true}),
    );
}
fn cleanup(m: &TestManifest, profiles: &mut ProfileLedger) {
    let mut grants = journal(m);
    grants.recover_execution_refs().unwrap();
    let bindings = grant_fixture_bindings(profiles);
    assert!(bindings.len() <= 2);
    // Revoke every grant before deleting any profile.
    for binding in &bindings {
        let profile = profiles.resolve(binding).unwrap();
        for view in grants.list().unwrap() {
            if view.state != GrantState::Revoked
                && grants.binding_for(&view.id).unwrap() == *binding
            {
                grants.revoke(&view.id, &profile).unwrap();
            }
        }
    }
    for binding in &bindings {
        profiles.delete_unreferenced(binding, &grants).unwrap();
    }
    assert!(
        grants
            .list()
            .unwrap()
            .iter()
            .all(|view| view.state == GrantState::Revoked)
    );
    assert_eq!(fixture_runtime_refs(&grants).1, 0);
    let baseline: Value =
        serde_json::from_slice(&fs::read(m.fixture_root.join("helper-baseline.json")).unwrap())
            .unwrap();
    let root = WindowsPinnedDirectory::open_existing(&m.root_a).unwrap();
    let image = WindowsPinnedDirectory::open_existing(&leaf(m)).unwrap();
    // ACE bytes, order, owner, group and protection as recorded; the
    // SE_DACL_AUTO_INHERITED bit as latched in the journal.
    assert!(fixture_restored(&grants, &root, &baseline["root"]));
    assert!(fixture_restored(&grants, &image, &baseline["image"]));
    let controls = json!({"root":fixture_descriptor(&root)["control"],"image":fixture_descriptor(&image)["control"]});
    stage(m).verify().unwrap();
    save(
        m,
        "helper-cleanup.json",
        &json!({"owned_profiles_removed":bindings.len(),"all_grants_revoked":true,"all_runtime_refs_closed":true,"aces_restored":true,"controls_after_revoke":controls}),
    );
}
/// N6, one-shot recovery of the 11/14 d3 fixture (amendment decision 2). The
/// grant journal is pinned by SHA-256 and the run's project grant, which
/// landed as A' while still Prepared, is revoked through the product path
/// without publishing Applied. The now-unreferenced W profile is deleted. The
/// R profile's Deleting record is left exactly as found (separate decision).
fn recover_d3(m: &TestManifest, profiles: &mut ProfileLedger) {
    use sha2::{Digest, Sha256};
    let state = m.fixture_root.join("state");
    let pinned = std::env::var("POLARIS_WINDOWS_D3_JOURNAL_SHA256")
        .expect("pinned d3 journal hash required");
    let journal_bytes = fs::read(state.join("windows-grants.json")).unwrap();
    let journal_sha256: String = Sha256::digest(&journal_bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        journal_sha256, pinned,
        "d3 journal differs from the pinned bytes"
    );
    let ledger_before = fs::read(state.join("windows-profiles.json")).unwrap();
    let root = WindowsPinnedDirectory::open_existing(&m.root_a).unwrap();
    let image = WindowsPinnedDirectory::open_existing(&leaf(m)).unwrap();
    let root_before = fixture_descriptor(&root);
    let image_before = fixture_descriptor(&image);
    let mut grants = journal(m);
    let pending: Vec<_> = grants
        .list()
        .unwrap()
        .into_iter()
        .filter(|view| view.state != GrantState::Revoked)
        .collect();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].state, GrantState::Prepared);
    let id = pending[0].id.clone();
    let binding = grants.binding_for(&id).unwrap();
    let profile = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    assert!(profile.binding().unwrap() == binding);
    grants.revoke(&id, &profile).unwrap();
    assert!(
        grants
            .list()
            .unwrap()
            .iter()
            .all(|view| view.state == GrantState::Revoked)
    );
    assert_eq!(fixture_runtime_refs(&grants).1, 0);
    let baseline: Value =
        serde_json::from_slice(&fs::read(m.fixture_root.join("helper-baseline.json")).unwrap())
            .unwrap();
    assert!(fixture_restored(&grants, &root, &baseline["root"]));
    assert!(fixture_restored(&grants, &image, &baseline["image"]));
    drop(profile);
    profiles.delete_unreferenced(&binding, &grants).unwrap();
    save(
        m,
        "d3-recovery.json",
        &json!({"journal_sha256_before":journal_sha256,"profile_ledger_sha256_before":Sha256::digest(&ledger_before).iter().map(|b| format!("{b:02x}")).collect::<String>(),"grant_id":id,"recorded_state":"prepared","revoked_without_applied":true,"root_control_before":root_before["control"],"root_control_after":fixture_descriptor(&root)["control"],"image_control":image_before["control"],"aces_restored":true,"w_profile_deleted":true,"r_profile_untouched":true}),
    );
}
#[test]
#[ignore = "Explicit frozen U5 helper runner outside Codex; creates at most two of four scoped test profiles"]
fn windows_helper_native_phase() {
    let phase = std::env::var("POLARIS_WINDOWS_HELPER_PHASE").expect("helper phase required");
    assert!(
        [
            "setup",
            "roundtrip",
            "spoof",
            "cancel",
            "host-abort",
            "recover-host",
            "cleanup",
            "recover-d3"
        ]
        .contains(&phase.as_str())
    );
    let _normal = HelperToken::current(true).expect("normal primary token required");
    // Same strict path/profile validation and namespace as existing U5 grants.
    let (m, mut profiles) = helper_fixture(phase == "setup");
    assert_eq!(
        m.fixture_root.parent().unwrap(),
        Path::new(
            r"D:\works\projects\codex\polaris-restored-20261112\windows-checks\stage1-m4-helper-native-20261114-01\fixture"
        )
    );
    match phase.as_str() {
        "setup" => setup(&m, &mut profiles),
        "roundtrip" => roundtrip(&m, &mut profiles),
        "spoof" => spoof(&m, &mut profiles),
        "cancel" => stop(&m, &mut profiles, false),
        "host-abort" => stop(&m, &mut profiles, true),
        "recover-host" => recover(&m),
        "cleanup" => cleanup(&m, &mut profiles),
        "recover-d3" => recover_d3(&m, &mut profiles),
        _ => unreachable!(),
    }
    println!("HELPER_PHASE_OK={phase}");
}
