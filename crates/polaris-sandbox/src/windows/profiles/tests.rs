//! Profile ledger units plus the pinned U5 fixture manifest shared by native phases.
use super::*;
use polaris_auth::protection::WindowsPrivateRoot;
use windows_sys::Win32::Security::Isolation::DeleteAppContainerProfile;

fn fixture() -> tempfile::TempDir {
    let root = std::env::var_os("POLARIS_WINDOWS_PROFILE_TEST_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    tempfile::tempdir_in(root).unwrap()
}
#[test]
fn windows_profile_unit_hresult_preserves_win32_absence_and_refusal() {
    for code in [2u32, 3] {
        let error = hresult((0x8007_0000 | code) as i32).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(error.raw_os_error(), Some(code as i32));
    }
    assert_eq!(
        hresult(0x8007_0005u32 as i32).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        hresult(0x8007_00b7u32 as i32).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        hresult(0x8000_4005u32 as i32).unwrap_err().kind(),
        io::ErrorKind::Other
    );
    assert!(hresult(0).is_ok());
    assert!(hresult(1).is_ok());
}
fn identity() -> WindowsFileIdentity {
    serde_json::from_value(
        serde_json::json!({"volume":1,"file_id":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16]}),
    )
    .unwrap()
}
fn record() -> Record {
    let root = "\\\\?\\D:\\profile-fixture".to_owned();
    let digest = Sha256::digest(root.as_bytes()).into();
    Record {
        name: profile_name(Namespace::Product, ProfileMode::ReadOnly, &digest),
        mode: ProfileMode::ReadOnly,
        canonical_root: root,
        root_digest: digest,
        root_identity: identity(),
        sid: "S-1-15-2-1234".into(),
        state: State::Creating,
        folder: None,
    }
}
fn storage(path: &Path) -> Storage {
    WindowsPrivateRoot::create_new(path).unwrap();
    Storage::open(path).unwrap()
}

#[test]
fn windows_profile_unit_names_preserve_all_256_bits_and_bounds() {
    assert_eq!(base32(&[0; 32]), "a".repeat(52));
    assert_eq!(base32(&[255; 32]), format!("{}q", "7".repeat(51)));
    let mut last = [0; 32];
    last[31] = 1;
    assert_ne!(base32(&last), base32(&[0; 32]));
    for mode in [ProfileMode::ReadOnly, ProfileMode::WorkspaceWrite] {
        assert_eq!(profile_name(Namespace::Product, mode, &last).len(), 62);
        assert_eq!(profile_name(Namespace::Fixture, mode, &last).len(), 61);
    }
    assert!(ProfileMode::from_sandbox(SandboxMode::FullAccess).is_err());
}
#[test]
fn windows_profile_unit_schema_rejects_foreign_digest_identity_and_state() {
    let row = record();
    let mut ledger = Ledger::empty();
    ledger.profiles.insert(row.name.clone(), row.clone());
    ledger.validate(Namespace::Product).unwrap();
    let mut changed = row.clone();
    changed.root_digest[31] ^= 1;
    ledger.profiles.insert(row.name.clone(), changed);
    assert!(ledger.validate(Namespace::Product).is_err());
    let mut changed = row.clone();
    changed.root_identity = serde_json::from_value(
        serde_json::json!({"volume":0,"file_id":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}),
    )
    .unwrap();
    ledger.profiles.insert(row.name.clone(), changed);
    assert!(ledger.validate(Namespace::Product).is_err());
    let mut changed = row.clone();
    changed.state = State::Bound;
    ledger.profiles.insert(row.name.clone(), changed);
    assert!(ledger.validate(Namespace::Product).is_err());
    ledger.profiles.insert(row.name.clone(), row);
    assert!(ledger.validate(Namespace::Fixture).is_err());
    let mut value = serde_json::to_value(&ledger).unwrap();
    value["unexpected"] = serde_json::json!(true);
    assert!(serde_json::from_value::<Ledger>(value).is_err());
}
#[test]
fn windows_profile_unit_outer_job_refuses_before_ledger_mutation() {
    if !super::super::current_process_in_job().unwrap() {
        return;
    }
    let temp = fixture();
    let missing = temp.path().join("must-not-be-created");
    assert!(
        matches!(ProfileLedger::open(&missing),Err(SandboxError::NotEnforced(message)) if message.contains("outer job"))
    );
    assert!(!missing.exists());
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
}
#[test]
fn windows_profile_unit_private_storage_publish_restart_and_exclusive_owner() {
    let temp = fixture();
    let path = temp.path().join("ledger");
    let store = storage(&path);
    assert!(store.read().unwrap().is_none());
    assert!(Storage::open(&path).is_err());
    let mut ledger = Ledger::empty();
    let row = record();
    ledger.profiles.insert(row.name.clone(), row);
    let snapshot = store.publish(&ledger, &None).unwrap();
    assert!(snapshot.is_some());
    drop(store);
    let store = Storage::open(&path).unwrap();
    assert_eq!(store.read().unwrap(), snapshot);
    let parsed: Ledger = serde_json::from_slice(&snapshot.unwrap().0).unwrap();
    parsed.validate(Namespace::Product).unwrap();
}
#[test]
fn windows_profile_unit_private_storage_stale_corrupt_and_over_budget_refuse() {
    let temp = fixture();
    let path = temp.path().join("ledger");
    let store = storage(&path);
    let snapshot = store.publish(&Ledger::empty(), &None).unwrap();
    let bytes = b"{\"changed\":true}";
    std::fs::write(path.join(LEDGER), bytes).unwrap();
    assert!(store.publish(&Ledger::empty(), &snapshot).is_err());
    assert_eq!(std::fs::read(path.join(LEDGER)).unwrap(), bytes);
    drop(store);
    assert!(ProfileLedger::open_inner(&path, Namespace::Product).is_err());
    std::fs::write(path.join(LEDGER), vec![b'x'; MAX_BYTES as usize + 1]).unwrap();
    let store = Storage::open(&path).unwrap();
    assert!(store.read().is_err());
    assert_eq!(
        std::fs::metadata(path.join(LEDGER)).unwrap().len(),
        MAX_BYTES + 1
    );
}
#[test]
fn windows_profile_unit_native_root_pins_reject_alias_and_preserve_canonical_identity() {
    let temp = fixture();
    let path = temp.path().join("root");
    std::fs::create_dir(&path).unwrap();
    let first = Root::open(&path).unwrap();
    let second = Root::open(&path).unwrap();
    assert_eq!(first.canonical, second.canonical);
    assert_eq!(first.digest, second.digest);
    assert_eq!(first.pin.identity(), second.pin.identity());
    assert!(first.canonical.starts_with("\\\\?\\"));
    assert!(Root::open(&path.with_file_name("root.")).is_err());
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::windows) struct TestManifest {
    schema_version: u32,
    pub(in crate::windows) fixture_root: PathBuf,
    pub(in crate::windows) root_a: PathBuf,
    pub(in crate::windows) root_b: PathBuf,
    profiles: Vec<String>,
}
fn live_manifest() -> TestManifest {
    read_live_manifest(false, None)
}
fn read_live_manifest(create_grant_fixture: bool, expected_base: Option<&Path>) -> TestManifest {
    assert!(
        !super::super::current_process_in_job().unwrap(),
        "U5 must run outside the Codex outer job"
    );
    assert_eq!(
        unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() },
        0,
        "normal token required"
    );
    let file = std::env::var_os("POLARIS_WINDOWS_PROFILE_MANIFEST")
        .expect("pinned U5 profile manifest required");
    let manifest: TestManifest = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(manifest.schema_version, 1);
    let old_base = Path::new(
        r"D:\works\projects\codex\polaris-restored-20261112\windows-checks\stage1-m4-profile-20261114-01\fixture",
    );
    let grant_base = Path::new(
        r"D:\works\projects\codex\polaris-restored-20261112\windows-checks\stage1-m4-grant-native-20261114-01\fixture",
    );
    let helper_base = Path::new(
        r"D:\works\projects\codex\polaris-restored-20261112\windows-checks\stage1-m4-helper-native-20261114-01\fixture",
    );
    let allowed = manifest.fixture_root.parent().expect("fixture parent");
    if let Some(expected) = expected_base {
        assert_eq!(
            allowed, expected,
            "Unexpected fixture scope before mutation"
        );
    }
    assert!(
        allowed == old_base || allowed == grant_base || allowed == helper_base,
        "Unknown fixture scope"
    );
    let base = WindowsPinnedDirectory::open_existing(allowed).unwrap();
    let actual = Root::open(&manifest.fixture_root).unwrap();
    assert_eq!(manifest.fixture_root.parent(), Some(allowed));
    assert_eq!(manifest.root_a, manifest.fixture_root.join("root-a"));
    assert_eq!(manifest.root_b, manifest.fixture_root.join("root-b"));
    if create_grant_fixture {
        assert!(allowed == grant_base || allowed == helper_base);
        assert!(
            !manifest.root_a.exists() && !manifest.root_b.exists(),
            "Fresh roots required; no adoption"
        );
        WindowsPrivateRoot::create_new(&manifest.root_a).unwrap();
        WindowsPrivateRoot::create_new(&manifest.root_b).unwrap();
        WindowsPrivateRoot::create_new(&manifest.fixture_root.join("state")).unwrap();
    }
    base.revalidate().unwrap();
    actual.pin.revalidate().unwrap();
    let mut names = Vec::new();
    for root in [&manifest.root_a, &manifest.root_b] {
        let root = Root::open(root).unwrap();
        for mode in [ProfileMode::ReadOnly, ProfileMode::WorkspaceWrite] {
            names.push(profile_name(Namespace::Fixture, mode, &root.digest));
        }
    }
    assert_eq!(manifest.profiles, names);
    assert_eq!(names.len(), 4);
    manifest
}
pub(in crate::windows) fn grant_fixture(create: bool) -> (TestManifest, ProfileLedger) {
    let manifest = read_live_manifest(create, None);
    assert!(
        [
        Path::new(
            r"D:\works\projects\codex\polaris-restored-20261112\windows-checks\stage1-m4-grant-native-20261114-01\fixture"
        ),
        Path::new(
            r"D:\works\projects\codex\polaris-restored-20261112\windows-checks\stage1-m4-helper-native-20261114-01\fixture"
        )].contains(&manifest.fixture_root.parent().unwrap())
    );
    let ledger =
        ProfileLedger::open_inner(&manifest.fixture_root.join("state"), Namespace::Fixture)
            .unwrap();
    (manifest, ledger)
}
pub(in crate::windows) fn helper_fixture(create: bool) -> (TestManifest, ProfileLedger) {
    let base = Path::new(
        r"D:\works\projects\codex\polaris-restored-20261112\windows-checks\stage1-m4-helper-native-20261114-01\fixture",
    );
    let manifest = read_live_manifest(create, Some(base));
    let ledger =
        ProfileLedger::open_inner(&manifest.fixture_root.join("state"), Namespace::Fixture)
            .unwrap();
    (manifest, ledger)
}
pub(in crate::windows) fn grant_fixture_bindings(ledger: &ProfileLedger) -> Vec<ProfileBinding> {
    assert!(matches!(ledger.namespace, Namespace::Fixture));
    ledger
        .ledger
        .profiles
        .values()
        .filter(|row| row.state != State::Deleted)
        .map(|row| {
            assert_eq!(
                row.state,
                State::Bound,
                "Unconfirmed fixture profile retained"
            );
            ledger
                .bind(
                    Root::open(Path::new(&row.canonical_root)).unwrap(),
                    row.clone(),
                )
                .unwrap()
                .binding()
                .unwrap()
        })
        .collect()
}
impl ProfileLedger {
    fn remove_fixture(&mut self, name: &str) -> io::Result<()> {
        preflight().map_err(|error| invalid(&error.to_string()))?;
        if !matches!(self.namespace, Namespace::Fixture) || Arc::strong_count(&self.storage) != 1 {
            return Err(invalid("Fixture profile still has a live lease"));
        }
        let mut row = self
            .ledger
            .profiles
            .get(name)
            .cloned()
            .ok_or_else(|| invalid("Unknown fixture profile"))?;
        if row.state != State::Bound {
            return Err(invalid("Unproven fixture profile is not deleted"));
        }
        let bound = self.bind(Root::open(Path::new(&row.canonical_root))?, row.clone())?;
        bound.verify()?;
        row.state = State::Deleting;
        self.ledger.profiles.insert(name.to_owned(), row.clone());
        self.save()?;
        drop(bound);
        let name = wide(OsStr::new(name))?;
        hresult(unsafe { DeleteAppContainerProfile(name.as_ptr()) })?;
        match folder(&row.sid) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(invalid("Profile folder remains after fixture deletion")),
        }
        row.state = State::Deleted;
        self.ledger.profiles.insert(row.name.clone(), row);
        self.save()
    }
}
struct Cleanup {
    ledger: Option<ProfileLedger>,
}
struct ForeignCleanup {
    name: String,
    sid: String,
    path: PathBuf,
    identity: WindowsFileIdentity,
    active: bool,
}
impl ForeignCleanup {
    fn remove(&mut self) -> io::Result<()> {
        if !self.active {
            return Ok(());
        }
        let (path, pin) = folder(&self.sid)?;
        if path != self.path || pin.identity() != self.identity {
            return Err(invalid("Foreign fixture generation changed; retained"));
        }
        drop(pin);
        let name = wide(OsStr::new(&self.name))?;
        hresult(unsafe { DeleteAppContainerProfile(name.as_ptr()) })?;
        match folder(&self.sid) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            _ => return Err(invalid("Foreign fixture removal is unconfirmed")),
        }
        self.active = false;
        Ok(())
    }
}
impl Drop for ForeignCleanup {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            eprintln!("Foreign fixture cleanup retained {}: {error}", self.name);
        }
    }
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(ledger) = &mut self.ledger {
            let names: Vec<_> = ledger
                .ledger
                .profiles
                .values()
                .filter(|r| r.state == State::Bound)
                .map(|r| r.name.clone())
                .collect();
            for name in names {
                if let Err(error) = ledger.remove_fixture(&name) {
                    eprintln!("Fixture profile cleanup retained {name}: {error}");
                }
            }
        }
    }
}

#[test]
fn windows_profile_live_bind_reuse_process_environment_and_cleanup() {
    let manifest = live_manifest();
    let state = manifest.fixture_root.join("state");
    WindowsPrivateRoot::create_new(&state).unwrap();
    let mut cleanup = Cleanup {
        ledger: Some(ProfileLedger::open_inner(&state, Namespace::Fixture).unwrap()),
    };
    let ledger = cleanup.ledger.as_mut().unwrap();
    preflight().unwrap();
    let read = ledger
        .ensure_inner(&manifest.root_a, ProfileMode::ReadOnly)
        .unwrap();
    let name = read.name().to_owned();
    let sid = read.0.record.sid.clone();
    let folder_id = read.0.folder.identity();
    let original = ledger.ledger.profiles.get(&name).unwrap().clone();
    let mut exchanged = original.clone();
    exchanged.root_identity = Root::open(&manifest.root_b).unwrap().pin.identity();
    ledger.ledger.profiles.insert(name.clone(), exchanged);
    ledger.save().unwrap();
    let before = ledger.snapshot.clone();
    let admission_refused = ledger
        .ensure_inner(&manifest.root_a, ProfileMode::ReadOnly)
        .is_err();
    let after = ledger.storage.read();
    let active_binding_refused = read.verify().is_err();
    // Restore fixture data before any assertion can unwind into cleanup.
    ledger.ledger.profiles.insert(name.clone(), original);
    ledger.save().unwrap();
    assert!(admission_refused);
    assert_eq!(after.unwrap(), before);
    assert!(active_binding_refused);
    read.verify().unwrap();
    assert!(matches!(
        super::super::run_profile_fixture(
            &read,
            Path::new(r"C:\polaris-missing-profile-fixture.exe"),
            &[],
            None,
            Some(read.local_app_data()),
            || false,
            || true
        ),
        Err(SandboxError::NotEnforced(_))
    ));
    assert!(ledger.remove_fixture(&name).is_err());
    let reused = ledger
        .ensure_inner(&manifest.root_a, ProfileMode::ReadOnly)
        .unwrap();
    assert_eq!(reused.0.record.sid, sid);
    assert_eq!(reused.0.folder.identity(), folder_id);
    drop(reused);
    let write = ledger
        .ensure_inner(&manifest.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    assert_ne!(write.name(), name);
    assert_ne!(write.0.record.sid, sid);
    drop(write);
    let mut system = vec![0; 32768];
    let length = unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
            system.as_mut_ptr(),
            system.len() as u32,
        )
    };
    assert!(length > 0 && (length as usize) < system.len());
    system.truncate(length as usize);
    use std::os::windows::ffi::OsStringExt;
    let powershell =
        PathBuf::from(OsString::from_wide(&system)).join(r"WindowsPowerShell\v1.0\powershell.exe");
    let script = "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); Get-ChildItem -LiteralPath $env:TEMP | Out-Null; $p=Join-Path $env:TEMP 'polaris-probe.txt'; [IO.File]::WriteAllText($p,'日本語'); [Console]::WriteLine([IO.File]::ReadAllText($p)); if($env:LOCALAPPDATA -eq $env:APPDATA){throw 'profile environment alias'}";
    let start = std::time::Instant::now();
    let out = super::super::run_profile_fixture(
        &read,
        &powershell,
        &[
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script.into(),
        ],
        None,
        Some(read.local_app_data()),
        || start.elapsed() > std::time::Duration::from_secs(20),
        || true,
    )
    .unwrap();
    assert_eq!(out.end, crate::ControlledEnd::Exited, "{out:?}");
    assert!(out.pending.is_none() && out.problem.is_none(), "{out:?}");
    assert!(out.status.unwrap().success(), "{out:?}");
    assert!(out.stdout.contains("日本語"), "{out:?}");
    drop(read);
    for name in [manifest.profiles[0].clone(), manifest.profiles[1].clone()] {
        ledger.remove_fixture(&name).unwrap();
    }
    println!("PROFILE_BIND_REUSE_TEMP_AND_CLEANUP_OK; root ACE/W-F1 root-write/W-F2 pending M4-c");
}

#[test]
fn windows_profile_live_unknown_profile_is_not_adopted_or_deleted() {
    let manifest = live_manifest();
    let root = Root::open(&manifest.root_b).unwrap();
    let name = profile_name(Namespace::Fixture, ProfileMode::ReadOnly, &root.digest);
    let wide_name = wide(OsStr::new(&name)).unwrap();
    let mut pointer = null_mut();
    hresult(unsafe {
        CreateAppContainerProfile(
            wide_name.as_ptr(),
            wide_name.as_ptr(),
            wide_name.as_ptr(),
            null(),
            0,
            &mut pointer,
        )
    })
    .unwrap();
    let allocation = SidAllocation(pointer);
    let sid = Sid::copy(allocation.0).unwrap().text().unwrap();
    let (path, pin) = folder(&sid).unwrap();
    let id = pin.identity();
    drop(pin);
    let mut foreign = ForeignCleanup {
        name: name.clone(),
        sid: sid.clone(),
        path: path.clone(),
        identity: id,
        active: true,
    };
    std::fs::write(manifest.fixture_root.join("foreign-profile-created.json"),serde_json::to_vec(&serde_json::json!({"name":name,"sid":sid,"path":path,"identity":id,"create_hresult":0})).unwrap()).unwrap();
    let state = manifest.fixture_root.join("foreign-state");
    WindowsPrivateRoot::create_new(&state).unwrap();
    let mut ledger = ProfileLedger::open_inner(&state, Namespace::Fixture).unwrap();
    preflight().unwrap();
    assert!(
        ledger
            .ensure_inner(&manifest.root_b, ProfileMode::ReadOnly)
            .is_err()
    );
    assert_eq!(
        ledger.ledger.profiles.get(&name).unwrap().state,
        State::Creating
    );
    assert!(ledger.remove_fixture(&name).is_err());
    assert_eq!(folder(&sid).unwrap().1.identity(), id);
    drop(ledger);
    let mut ledger = ProfileLedger::open_inner(&state, Namespace::Fixture).unwrap();
    assert!(
        ledger
            .ensure_inner(&manifest.root_b, ProfileMode::ReadOnly)
            .is_err()
    );
    // This test created the foreign profile itself with S_OK and captured its
    // native generation; cleanup authority is that receipt, not the Creating row.
    let (current_path, current) = folder(&sid).unwrap();
    assert_eq!(current_path, path);
    assert_eq!(current.identity(), id);
    drop(current);
    foreign.remove().unwrap();
    assert!(matches!(folder(&sid),Err(error) if error.kind()==io::ErrorKind::NotFound));
}
