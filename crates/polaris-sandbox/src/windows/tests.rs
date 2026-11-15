//! Windows process owner: command lines, capture bounds, job flags and live U5 runs.
use super::*;
use crate::controlled::capture::LIMIT;

fn policy() -> SandboxPolicy {
    SandboxPolicy::new(SandboxMode::FullAccess, &[]).unwrap()
}
fn arguments(mode: &str) -> Vec<String> {
    vec![
        "windows::tests::fixture_worker".into(),
        format!("fixture-mode={mode}"),
        "--exact".into(),
        "--nocapture".into(),
        "--test-threads=1".into(),
    ]
}
fn live() {
    assert!(
        !current_process_in_job().unwrap(),
        "U5 requires a normal PowerShell outside the Codex outer job"
    );
    // SAFETY: query only, no elevation request or token changes.
    assert_eq!(
        unsafe { windows_sys::Win32::UI::Shell::IsUserAnAdmin() },
        0,
        "normal non-administrator token required"
    );
}
fn run(mode: &str, input: Option<&str>, cancelled: impl FnMut() -> bool) -> ControlledOutcome {
    run_authorized(
        &policy(),
        &std::env::current_exe().unwrap(),
        &arguments(mode),
        input,
        None,
        cancelled,
        || true,
    )
    .unwrap()
}
fn closed(outcome: &ControlledOutcome) {
    assert!(outcome.pending.is_none(), "{outcome:?}");
    assert!(outcome.problem.is_none(), "{outcome:?}");
    assert!(outcome.stdout_eof && outcome.stderr_eof, "{outcome:?}");
}
fn descendant_id(text: &str) -> u32 {
    let start = text.find("CHILD_PID=").expect("child PID receipt") + "CHILD_PID=".len();
    text[start..]
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap()
}
fn assert_dead(pid: u32) {
    // PID is used only to observe the fixture, never as kill authority.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(87));
    } else {
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        assert_eq!(
            unsafe { WaitForSingleObject(raw(&handle), 2000) },
            WAIT_OBJECT_0
        );
    }
}

#[test]
fn windows_unit_command_line_quotes_unicode_empty_backslash_and_quote() {
    let args = vec![
        String::new(),
        "日本語".into(),
        "a b".into(),
        "a\"b".into(),
        "C:\\tail\\".into(),
    ];
    let actual = command_line(Path::new("C:\\Program Files\\fixture.exe"), &args).unwrap();
    let expected =
        "\"C:\\Program Files\\fixture.exe\" \"\" \"日本語\" \"a b\" \"a\\\"b\" \"C:\\tail\\\\\"\0";
    assert_eq!(String::from_utf16(&actual).unwrap(), expected);
    assert!(command_line(Path::new("C:\\f.exe"), &["bad\0argument".into()]).is_err());
    assert!(command_line(Path::new("C:\\f.exe"), &["x".repeat(32767)]).is_err());
}
#[test]
fn windows_unit_capture_bounds_lossy_utf8_without_false_eof() {
    let mut capture = Capture::default();
    capture.push(&vec![0xff; LIMIT + 8192]);
    assert_eq!(capture.bytes.len(), LIMIT);
    assert!(capture.truncated && !capture.eof);
    let text = capture.text();
    assert!(text.len() <= LIMIT);
    assert!(text.is_char_boundary(text.len()));
}
#[test]
fn windows_unit_job_flags_never_allow_breakaway() {
    assert_eq!(
        JOB_LIMITS & (JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK),
        0
    );
    assert_ne!(JOB_LIMITS & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, 0);
    assert_eq!(
        UI_LIMITS,
        JOB_OBJECT_UILIMIT_HANDLES
            | JOB_OBJECT_UILIMIT_READCLIPBOARD
            | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
            | JOB_OBJECT_UILIMIT_GLOBALATOMS
            | JOB_OBJECT_UILIMIT_DESKTOP
            | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
            | JOB_OBJECT_UILIMIT_EXITWINDOWS
    );
    assert_eq!(
        CREATE_FLAGS & (CREATE_BREAKAWAY_FROM_JOB | CREATE_SUSPENDED),
        0
    );
}
#[test]
fn windows_unit_outer_job_refuses_before_callbacks_and_creation() {
    let mut value = 0;
    assert_ne!(
        unsafe { IsProcessInJob(GetCurrentProcess(), null_mut(), &mut value) },
        0
    );
    assert_eq!(current_process_in_job().unwrap(), value != 0);
    if value != 0 {
        let result = run_authorized(
            &policy(),
            Path::new("C:\\missing-fixture.exe"),
            &[],
            None,
            None,
            || panic!("cancel callback before preflight"),
            || panic!("authorization before preflight"),
        );
        assert!(
            matches!(result,Err(SandboxError::NotEnforced(message)) if message.contains("outer job"))
        );
    } else {
        preflight().unwrap();
    }
}

#[test]
fn windows_live_full_access_stdio_unicode_and_capture_limit() {
    live();
    let out = run("echo-日本語", Some(&"x".repeat(512 * 1024)), || false);
    closed(&out);
    assert_eq!(out.end, ControlledEnd::Exited);
    assert!(out.status.unwrap().success());
    assert!(out.stdout.contains("UNICODE=日本語"));
    assert!(out.stdout_truncated && out.stderr_truncated);
    assert!(out.stdout.len() <= LIMIT && out.stderr.len() <= LIMIT);
    assert!(out.stdout.contains(&"x".repeat(4096)) && out.stderr.contains(&"x".repeat(4096)));
}
#[test]
fn windows_live_full_access_exit_259_is_not_still_active() {
    live();
    let out = run("exit259", None, || false);
    closed(&out);
    assert_eq!(out.end, ControlledEnd::Exited);
    assert_eq!(out.status.unwrap().code(), Some(259));
}

#[test]
fn windows_live_no_stdin_reaches_eof_promptly() {
    live();
    let start = Instant::now();
    let out = run("echo-日本語", None, || {
        start.elapsed() > Duration::from_secs(2)
    });
    closed(&out);
    assert_eq!(out.end, ControlledEnd::Exited);
    assert!(out.status.unwrap().success());
    assert!(out.stdout.contains("UNICODE=日本語"));
}

#[test]
fn windows_live_literal_arguments_roundtrip() {
    live();
    let payload = "日本語 a b \"quoted\" C:\\tail\\";
    let mut args = arguments("argv");
    args.push(format!("fixture-payload={payload}"));
    let out = run_authorized(
        &policy(),
        &std::env::current_exe().unwrap(),
        &args,
        None,
        None,
        || false,
        || true,
    )
    .unwrap();
    closed(&out);
    assert!(out.status.unwrap().success());
    assert!(out.stdout.contains(&format!(
        "ARGV_JSON={}",
        serde_json::to_string(payload).unwrap()
    )));
}
#[test]
fn windows_live_full_access_early_stdin_close_keeps_exit_status() {
    live();
    let out = run("exit42", Some(&"x".repeat(512 * 1024)), || false);
    closed(&out);
    assert_eq!(out.status.unwrap().code(), Some(42));
}
#[test]
fn windows_live_cancel_before_spawn_and_authorization_expiry() {
    live();
    let exe = std::env::current_exe().unwrap();
    let out = run_authorized(
        &policy(),
        &exe,
        &arguments("sleep"),
        None,
        None,
        || true,
        || panic!("authorization after cancel"),
    )
    .unwrap();
    assert_eq!(out.end, ControlledEnd::CancelledBeforeSpawn);
    assert!(out.status.is_none());
    closed(&out);
    assert!(matches!(
        run_authorized(
            &policy(),
            &exe,
            &arguments("sleep"),
            None,
            None,
            || false,
            || false
        ),
        Err(SandboxError::NotEnforced(_))
    ));
    assert!(matches!(
        run_authorized(
            &policy(),
            Path::new("C:\\polaris-missing-fixture.exe"),
            &[],
            None,
            None,
            || false,
            || true
        ),
        Err(SandboxError::Io(_))
    ));
}
#[test]
fn windows_live_timeout_stops_child_and_grandchild() {
    live();
    let start = Instant::now();
    let out = run("tree", Some(&"x".repeat(512 * 1024)), || {
        start.elapsed() > Duration::from_secs(1)
    });
    closed(&out);
    assert_eq!(out.end, ControlledEnd::Cancelled);
    assert_dead(descendant_id(&out.stdout));
    assert!(start.elapsed() < Duration::from_secs(5));
}
#[test]
fn windows_live_direct_exit_and_eof_stop_remaining_descendant() {
    live();
    let out = run("orphan", None, || false);
    closed(&out);
    assert_eq!(out.end, ControlledEnd::Exited);
    assert_dead(descendant_id(&out.stdout));
}
#[test]
fn windows_live_callback_unwind_retains_cleanup_until_tree_stopped() {
    live();
    let mut calls = 0;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run("sleep", None, || {
            calls += 1;
            if calls > 1 {
                panic!("fixture callback unwind")
            }
            false
        })
    }));
    assert!(result.is_err());
    let mut pending = take_pending_cleanups();
    assert_eq!(pending.len(), 1);
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if pending[0].try_stop_and_reap().unwrap().is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "{pending:?}");
        thread::sleep(TICK);
    }
    assert!(pending[0].child_id().is_none());
    assert!(take_pending_cleanups().is_empty());
}
#[test]
fn windows_live_unrelated_inheritable_handle_does_not_reach_child() {
    live();
    let sentinel = unsafe { CreateEventW(null(), 1, 0, null()) };
    assert!(!sentinel.is_null());
    let sentinel = unsafe { OwnedHandle::from_raw_handle(sentinel) };
    assert_ne!(
        unsafe { SetHandleInformation(raw(&sentinel), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) },
        0
    );
    let out = run(&format!("handle-{}", raw(&sentinel) as usize), None, || {
        false
    });
    closed(&out);
    assert!(out.status.unwrap().success(), "{out:?}");
    assert!(out.stdout.contains("UNRELATED_HANDLE_PROBED"));
    assert_eq!(
        unsafe { WaitForSingleObject(raw(&sentinel), 0) },
        WAIT_TIMEOUT,
        "unrelated event capability leaked to child"
    );
}
#[test]
fn windows_live_run_confined_uses_native_owner() {
    live();
    let out = crate::run_confined(
        &policy(),
        &std::env::current_exe().unwrap(),
        &arguments("echo-日本語"),
        Some("literal input 日本語"),
    )
    .unwrap();
    assert_eq!(out.status, 0);
    assert!(out.stdout.contains("literal input 日本語"));
}

/// Fixture executable entry: only a synthetic payload, selected by libtest filters.
#[test]
fn fixture_worker() {
    let Some(mode) =
        std::env::args().find_map(|a| a.strip_prefix("fixture-mode=").map(str::to_owned))
    else {
        return;
    };
    match mode.as_str() {
        "echo-日本語" => {
            println!("UNICODE=日本語");
            let mut input = std::io::stdin().lock();
            let mut output = std::io::stdout().lock();
            let mut error = std::io::stderr().lock();
            let mut bytes = [0; 8192];
            loop {
                let n = input.read(&mut bytes).unwrap();
                if n == 0 {
                    break;
                }
                output.write_all(&bytes[..n]).unwrap();
                error.write_all(&bytes[..n]).unwrap();
            }
        }
        "exit259" => std::process::exit(259),
        "exit42" => std::process::exit(42),
        "argv" => {
            let payload = std::env::args()
                .find_map(|a| a.strip_prefix("fixture-payload=").map(str::to_owned))
                .unwrap();
            println!("ARGV_JSON={}", serde_json::to_string(&payload).unwrap());
        }
        "sleep" => thread::sleep(Duration::from_secs(120)),
        "tree" | "orphan" => {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command.args(arguments("sleep"));
            if mode == "orphan" {
                command
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
            }
            let mut child = command.spawn().unwrap();
            println!("CHILD_PID={}", child.id());
            std::io::stdout().flush().unwrap();
            if mode == "orphan" {
                std::process::exit(0);
            }
            child.wait().unwrap();
        }
        mode if mode.starts_with("handle-") => {
            let handle = mode[7..].parse::<usize>().unwrap() as HANDLE;
            // A numeric slot may be reused by the loader. The parent observes
            // its original event capability, rather than an unrelated object.
            unsafe {
                SetEvent(handle);
            }
            println!("UNRELATED_HANDLE_PROBED");
        }
        _ => panic!("unknown synthetic fixture mode"),
    }
}
