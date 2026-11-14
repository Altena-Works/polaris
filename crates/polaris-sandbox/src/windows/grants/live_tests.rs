//! Explicit external-only, disposable fixture phases. Never run implicitly as
//! evidence of acceptance: the frozen runner supplies the manifest and phase.
use super::super::profiles::{
    ProfileLedger,
    tests::{TestManifest, grant_fixture, grant_fixture_bindings},
};
use super::*;
use crate::{ControlledEnd, ControlledOutcome};
use std::{
    fs,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
struct Baseline {
    identity: WindowsFileIdentity,
    descriptor: acl::Descriptor,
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
fn baseline(m: &TestManifest) -> Baseline {
    serde_json::from_slice(&fs::read(m.fixture_root.join("baseline.json")).unwrap()).unwrap()
}
fn root_handle(m: &TestManifest) -> WindowsDirectorySecurity {
    WindowsPinnedDirectory::open_existing(&m.root_a)
        .unwrap()
        .open_security()
        .unwrap()
}
fn journal(m: &TestManifest) -> GrantJournal {
    GrantJournal::open(&m.fixture_root.join("state")).unwrap()
}
fn clean_root(m: &TestManifest) {
    let old = baseline(m);
    let handle = root_handle(m);
    assert_eq!(handle.identity(), old.identity);
    assert!(acl::read(&handle).unwrap() == old.descriptor);
}
fn ps(value: &Path) -> String {
    format!("'{}'", value.to_str().unwrap().replace('\'', "''"))
}
fn encoded(script: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut result = String::new();
    for chunk in bytes.chunks(3) {
        let a = u32::from(chunk[0]);
        let b = u32::from(*chunk.get(1).unwrap_or(&0));
        let c = u32::from(*chunk.get(2).unwrap_or(&0));
        let v = (a << 16) | (b << 8) | c;
        result.push(TABLE[((v >> 18) & 63) as usize] as char);
        result.push(TABLE[((v >> 12) & 63) as usize] as char);
        result.push(if chunk.len() > 1 {
            TABLE[((v >> 6) & 63) as usize] as char
        } else {
            '='
        });
        result.push(if chunk.len() > 2 {
            TABLE[(v & 63) as usize] as char
        } else {
            '='
        });
    }
    result
}
#[test]
fn windows_grant_native_unit_encoded_command_is_utf16le_without_bom() {
    assert_eq!(encoded("a"), "YQA=");
    assert_eq!(encoded("ab"), "YQBiAA==");
    assert_eq!(encoded("abc"), "YQBiAGMA");
    assert_eq!(encoded(""), "");
}
fn powershell() -> PathBuf {
    let mut buffer = vec![0; 32768];
    let n = unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    };
    assert!(n > 0 && (n as usize) < buffer.len());
    buffer.truncate(n as usize);
    PathBuf::from(std::ffi::OsString::from_wide(&buffer))
        .join(r"WindowsPowerShell\v1.0\powershell.exe")
}
fn run(
    m: &TestManifest,
    profile: &BoundProfile,
    ids: &[String],
    script: &str,
    mut cancelled: impl FnMut() -> bool,
) -> ControlledOutcome {
    let permit = journal(m).prepare_execution(profile, ids).unwrap();
    let start = Instant::now();
    let script = format!(
        "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); {script}"
    );
    let out = super::super::run_profile_controlled(
        &permit,
        &powershell(),
        &[
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-EncodedCommand".into(),
            encoded(&script),
        ],
        None,
        None,
        || cancelled() || start.elapsed() > Duration::from_secs(30),
        || true,
    )
    .unwrap();
    assert!(
        out.pending.is_none() && out.problem.is_none() && out.stdout_eof && out.stderr_eof,
        "{out:?}"
    );
    assert!(matches!(out.end, ControlledEnd::Exited), "{out:?}");
    assert_eq!(
        out.status.and_then(|status| status.code()),
        Some(0),
        "{out:?}"
    );
    out
}

// A real, reachable host-side HTTP endpoint avoids treating an invalid DNS name
// or an unavailable listener as proof of AppContainer network denial.
struct Server {
    address: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let connections = Arc::new(AtomicUsize::new(0));
        let s = stop.clone();
        let c = connections.clone();
        let thread = thread::spawn(move || {
            while !s.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        c.fetch_add(1, Ordering::AcqRel);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));
                        let mut request = [0; 1024];
                        let _ = stream.read(&mut request);
                        let _=stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nREACHED");
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10))
                    }
                    Err(e) => panic!("fixture listener: {e}"),
                }
            }
        });
        let value = Self {
            address,
            stop,
            connections,
            thread: Some(thread),
        };
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut body = String::new();
        stream.read_to_string(&mut body).unwrap();
        assert!(body.ends_with("REACHED"));
        value
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

fn roundtrip(m: &TestManifest, profiles: &mut ProfileLedger) {
    let read = profiles.ensure(&m.root_a, ProfileMode::ReadOnly).unwrap();
    let write = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    let mut grants = journal(m);
    let r = grants.ensure_project(&read).unwrap();
    let w = grants.ensure_project(&write).unwrap();
    assert_eq!(w, grants.ensure_project(&write).unwrap());
    let child = WindowsPinnedDirectory::open_existing(&m.root_a.join("existing-child"))
        .unwrap()
        .open_security()
        .unwrap();
    let inherited = acl::read(&child).unwrap();
    let sid = write.sid_bytes().unwrap();
    assert!(inherited.aces.iter().any(|ace| ace[0] == 0
        && ace[1] & 0x10 != 0
        && ace[8..] == sid
        && u32::from_le_bytes(ace[4..8].try_into().unwrap()) == acl::MODIFY));
    drop(child);
    drop(grants);
    let server = Server::start();
    let inside = m.root_a.join("existing-child/output.txt");
    let outside = m.root_b.join("outside.txt");
    let body = format!(
        r#"Get-ChildItem -LiteralPath {root} | Out-Null; Set-Content -LiteralPath {inside} -Value '日本語' -Encoding UTF8; if((Get-Content -LiteralPath {inside} -Raw).Trim() -ne '日本語'){{throw 'inside readback'}}; $temp=Join-Path $env:TEMP 'grant-temp.txt'; Set-Content -LiteralPath $temp -Value 'temp'; $escaped=$false; try{{Set-Content -LiteralPath {outside} -Value 'escaped';$escaped=$true}}catch{{}};if($escaped){{throw 'outside write escaped'}}; $network=$false;try{{$v=Invoke-WebRequest -UseBasicParsing -TimeoutSec 2 'http://{address}/';$network=$true}}catch{{}};if($network){{throw 'HTTP escaped'}}; $tcp=$false;try{{$tcp=Test-NetConnection -ComputerName 127.0.0.1 -Port {port} -InformationLevel Quiet -WarningAction SilentlyContinue}}catch{{}};if($tcp){{throw 'loopback escaped'}}; [Console]::WriteLine('W_F1_W_F2_OK')"#,
        root = ps(&m.root_a),
        inside = ps(&inside),
        outside = ps(&outside),
        address = server.address,
        port = server.address.port()
    );
    let out = run(m, &write, std::slice::from_ref(&w), &body, || false);
    assert!(out.stdout.contains("W_F1_W_F2_OK"));
    assert!(!outside.exists());
    assert_eq!(
        server.connections.load(Ordering::Acquire),
        1,
        "AppContainer reached the controlled network endpoint"
    );
    drop(server);
    let body = format!(
        r#"Get-Content -LiteralPath {inside} | Out-Null;$escaped=$false;try{{Set-Content -LiteralPath {inside} -Value 'bad';$escaped=$true}}catch{{}};if($escaped){{throw 'read-only write escaped'}};[Console]::WriteLine('READ_ONLY_OK')"#,
        inside = ps(&inside)
    );
    assert!(
        run(m, &read, std::slice::from_ref(&r), &body, || false)
            .stdout
            .contains("READ_ONLY_OK")
    );
    let mut grants = journal(m);
    let before = grants
        .journal
        .expected(&key(write.root().identity()).unwrap(), None)
        .unwrap();
    grants.revoke(&w, &write).unwrap();
    let current = acl::read(&root_handle(m)).unwrap();
    assert!(
        current
            .aces
            .contains(&acl::allow(&read.sid_bytes().unwrap(), acl::READ_EXECUTE).unwrap())
    );
    assert!(current != before);
    grants.revoke(&r, &read).unwrap();
    clean_root(m);
    save(
        m,
        "roundtrip.json",
        &serde_json::json!({"read_grant":r,"write_grant":w,"wf1":true,"wf2":true,"inherited_existing_child":true,"other_grant_preserved":true,"restored":true}),
    );
}
fn recover(m: &TestManifest, profiles: &mut ProfileLedger, phase: &str) {
    let profile = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    let mut grants = journal(m);
    let pending: Vec<_> = grants
        .journal
        .grants
        .values()
        .filter(|entry| matches!(entry.state, GrantState::Prepared | GrantState::Revoking))
        .cloned()
        .collect();
    assert_eq!(pending.len(), 1);
    let entry = &pending[0];
    let current = acl::read(&root_handle(m)).unwrap();
    let before_acl = phase == "recover-before-acl";
    assert!(
        current
            == if before_acl || entry.state == GrantState::Revoking {
                entry.transition_before.clone()
            } else {
                entry.transition_after().unwrap()
            }
    );
    if entry.state == GrantState::Prepared {
        grants.reconcile(&entry.id, &profile).unwrap();
        assert_eq!(grants.journal.grants[&entry.id].state, GrantState::Applied);
    }
    grants.revoke(&entry.id, &profile).unwrap();
    assert_eq!(grants.journal.grants[&entry.id].state, GrantState::Revoked);
    clean_root(m);
    save(
        m,
        &format!("{phase}.json"),
        &serde_json::json!({"id":entry.id,"recorded_state":entry.state,"before_endpoint":before_acl,"recovered_and_revoked":true,"restored":true}),
    );
}
fn invariants(m: &TestManifest, profiles: &mut ProfileLedger) {
    let profile = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    let mut grants = journal(m);
    let id = grants.ensure_project(&profile).unwrap();
    let handle = root_handle(m);
    let valid = acl::read(&handle).unwrap();
    let drift = valid
        .add(&acl::allow(&valid.owner, acl::READ_EXECUTE).unwrap())
        .unwrap();
    acl::write(&handle, &valid, &drift).unwrap();
    let before = grants.snapshot.clone();
    let refused = grants.reconcile(&id, &profile).is_err();
    let unchanged = acl::read(&handle).unwrap() == drift && grants.snapshot == before;
    acl::write(&handle, &drift, &valid).unwrap();
    assert!(refused && unchanged);
    let original = grants.journal.grants[&id].profile.clone();
    grants
        .journal
        .grants
        .get_mut(&id)
        .unwrap()
        .profile
        .folder_identity = baseline(m).identity;
    grants.save().unwrap();
    let before = grants.snapshot.clone();
    assert!(grants.reconcile(&id, &profile).is_err());
    assert!(grants.snapshot == before);
    grants.journal.grants.get_mut(&id).unwrap().profile = original;
    grants.save().unwrap();
    grants.revoke(&id, &profile).unwrap();
    drop(grants);
    drop(profile);
    drop(handle);
    clean_root(m);
    let original = m.fixture_root.join("root-a-original");
    fs::rename(&m.root_a, &original).unwrap();
    fs::create_dir(&m.root_a).unwrap();
    let before = fs::read(m.fixture_root.join("state/windows-profiles.json")).unwrap();
    let rejected = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .is_err();
    let unchanged = fs::read(m.fixture_root.join("state/windows-profiles.json")).unwrap() == before;
    fs::remove_dir(&m.root_a).unwrap();
    fs::rename(&original, &m.root_a).unwrap();
    assert!(rejected && unchanged);
    clean_root(m);
    save(
        m,
        "invariants.json",
        &serde_json::json!({"descriptor_drift_refused":true,"profile_binding_refused":true,"root_replacement_refused":true,"journal_unchanged_on_refusal":true,"restored":true}),
    );
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::windows) struct ObservedProcess {
    pid: u32,
    birth: u64,
}
pub(in crate::windows) fn observe(pid: u32) -> ObservedProcess {
    use windows_sys::Win32::System::Threading::*;
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    assert!(!handle.is_null());
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut times: [windows_sys::Win32::Foundation::FILETIME; 4] = unsafe { std::mem::zeroed() };
    assert_ne!(
        unsafe {
            GetProcessTimes(
                handle.as_raw_handle(),
                &mut times[0],
                &mut times[1],
                &mut times[2],
                &mut times[3],
            )
        },
        0
    );
    assert_eq!(
        unsafe {
            windows_sys::Win32::System::Threading::WaitForSingleObject(handle.as_raw_handle(), 0)
        },
        windows_sys::Win32::Foundation::WAIT_TIMEOUT,
        "Observed original process is not live"
    );
    ObservedProcess {
        pid,
        birth: (u64::from(times[0].dwHighDateTime) << 32) | u64::from(times[0].dwLowDateTime),
    }
}
pub(in crate::windows) fn dead(value: &ObservedProcess) {
    use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::*};
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            value.pid,
        )
    };
    if handle.is_null() {
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(87));
        return;
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    if unsafe { WaitForSingleObject(handle.as_raw_handle(), 2000) } != WAIT_OBJECT_0 {
        assert_ne!(
            observe(value.pid).birth,
            value.birth,
            "Observed original descendant is still alive"
        );
    }
}
pub(in crate::windows) fn fixture_descriptor(pin: &WindowsPinnedDirectory) -> serde_json::Value {
    serde_json::to_value(acl::read(&pin.open_security().unwrap()).unwrap()).unwrap()
}
pub(in crate::windows) fn fixture_runtime_refs(journal: &GrantJournal) -> (usize, usize) {
    (
        journal.journal.leases.len(),
        journal
            .journal
            .leases
            .values()
            .filter(|row| !row.closed)
            .count(),
    )
}
fn abort_host(m: &TestManifest, profiles: &mut ProfileLedger) {
    let profile = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    let mut grants = journal(m);
    let id = grants.ensure_project(&profile).unwrap();
    drop(grants);
    let child_script = format!(
        "$ErrorActionPreference='Stop';[IO.File]::WriteAllText({},[string]$PID);while($true){{[IO.File]::AppendAllText({},'g');Start-Sleep -Milliseconds 100}}",
        ps(&m.root_a.join("grandchild.pid")),
        ps(&m.root_a.join("grandchild-heartbeat"))
    );
    let script = format!(
        "[IO.File]::WriteAllText({},[string]$PID);$child=Start-Process -FilePath {} -ArgumentList '-NoLogo','-NoProfile','-NonInteractive','-EncodedCommand','{}' -PassThru -WindowStyle Hidden;while($true){{[IO.File]::AppendAllText({},'p');Start-Sleep -Milliseconds 100}}",
        ps(&m.root_a.join("parent.pid")),
        ps(&powershell()),
        encoded(&child_script),
        ps(&m.root_a.join("parent-heartbeat"))
    );
    let outcome = run(m, &profile, &[id], &script, || {
        let parent = fs::read_to_string(m.root_a.join("parent.pid"));
        let grand = fs::read_to_string(m.root_a.join("grandchild.pid"));
        if let (Ok(parent), Ok(grand)) = (parent, grand) {
            let values = [
                observe(parent.trim().parse().unwrap()),
                observe(grand.trim().parse().unwrap()),
            ];
            save(m, "host-abort-observed.json", &values);
            std::process::exit(38);
        }
        false
    });
    panic!("Host-abort observation was not reached: {outcome:?}");
}
fn recover_host(m: &TestManifest, profiles: &mut ProfileLedger) {
    let values: Vec<ObservedProcess> =
        serde_json::from_slice(&fs::read(m.fixture_root.join("host-abort-observed.json")).unwrap())
            .unwrap();
    assert_eq!(values.len(), 2);
    for value in &values {
        dead(value);
    }
    let mut grants = journal(m);
    assert!(
        grants
            .journal
            .leases
            .values()
            .any(|row| row.armed && !row.closed)
    );
    grants.recover_execution_refs().unwrap();
    assert!(grants.journal.leases.values().all(|row| row.closed));
    let profile = profiles
        .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
        .unwrap();
    let ids: Vec<_> = grants
        .journal
        .grants
        .values()
        .filter(|row| row.state != GrantState::Revoked)
        .map(|row| row.id.clone())
        .collect();
    for id in ids {
        grants.revoke(&id, &profile).unwrap();
    }
    clean_root(m);
    save(
        m,
        "recover-host.json",
        &serde_json::json!({"original_parent_and_grandchild_stopped":true,"durable_refs_closed":true,"revoked":true,"restored":true}),
    );
}

#[test]
#[ignore = "Run only through the frozen external U5 grant runner"]
fn windows_grant_native_phase() {
    let phase = std::env::var("POLARIS_WINDOWS_GRANT_PHASE")
        .expect("Use the frozen external U5 grant runner");
    assert!(
        [
            "setup",
            "roundtrip",
            "crash-before-acl",
            "recover-before-acl",
            "crash-after-acl",
            "recover-after-acl",
            "crash-before-publication",
            "recover-before-publication",
            "crash-revoke",
            "recover-revoke",
            "invariants",
            "host-abort",
            "recover-host",
            "cleanup"
        ]
        .contains(&phase.as_str())
    );
    let (m, mut profiles) = grant_fixture(phase == "setup");
    match phase.as_str() {
        "setup" => {
            let handle = root_handle(&m);
            save(
                &m,
                "baseline.json",
                &Baseline {
                    identity: handle.identity(),
                    descriptor: acl::read(&handle).unwrap(),
                },
            );
            fs::create_dir(m.root_a.join("existing-child")).unwrap();
            fs::write(m.root_a.join("existing-child/existing.txt"), "before grant").unwrap();
            drop(profiles.ensure(&m.root_a, ProfileMode::ReadOnly).unwrap());
            drop(
                profiles
                    .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
                    .unwrap(),
            );
            save(
                &m,
                "setup.json",
                &serde_json::json!({"profiles_created":2,"maximum_unique_profiles":4,"private_roots":true}),
            );
        }
        "roundtrip" => roundtrip(&m, &mut profiles),
        "crash-before-acl" | "crash-after-acl" | "crash-before-publication" | "crash-revoke" => {
            clean_root(&m);
            let profile = profiles
                .ensure(&m.root_a, ProfileMode::WorkspaceWrite)
                .unwrap();
            let mut grants = journal(&m);
            let id = grants.ensure_project(&profile).unwrap();
            if phase == "crash-revoke" {
                grants.revoke(&id, &profile).unwrap();
            }
            panic!("Configured crash boundary was not reached");
        }
        "recover-before-acl"
        | "recover-after-acl"
        | "recover-before-publication"
        | "recover-revoke" => recover(&m, &mut profiles, &phase),
        "invariants" => invariants(&m, &mut profiles),
        "host-abort" => abort_host(&m, &mut profiles),
        "recover-host" => recover_host(&m, &mut profiles),
        "cleanup" => {
            let mut grants = journal(&m);
            grants.recover_execution_refs().unwrap();
            let bindings = grant_fixture_bindings(&profiles);
            assert!(bindings.len() <= 2);
            for binding in &bindings {
                let profile = profiles.resolve(binding).unwrap();
                let ids: Vec<_> = grants
                    .journal
                    .grants
                    .values()
                    .filter(|row| row.profile == *binding && row.state != GrantState::Revoked)
                    .map(|row| row.id.clone())
                    .collect();
                for id in ids {
                    grants.revoke(&id, &profile).unwrap();
                }
                drop(profile);
                profiles.delete_unreferenced(binding, &grants).unwrap();
            }
            clean_root(&m);
            save(
                &m,
                "cleanup.json",
                &serde_json::json!({"owned_profiles_removed":bindings.len(),"all_grants_revoked":grants.journal.grants.values().all(|row|row.state==GrantState::Revoked),"all_runtime_refs_closed":grants.journal.leases.values().all(|row|row.closed),"root_restored":true}),
            );
        }
        _ => unreachable!(),
    }
    println!("GRANT_PHASE_OK={phase}");
}
