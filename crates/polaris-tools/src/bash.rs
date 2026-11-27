//! `bash` tool. Runs a command inside a confined `/bin/sh`.
//!
//! It does not go through the predicate. Because it can execute arbitrary
//! code, what it will touch cannot be determined ahead of time. Attempt it,
//! and if it is refused, return the reason to the model.

#[cfg(not(windows))]
use std::path::Path;

use polaris_sandbox::{SandboxPolicy, run_confined};

use crate::{ToolError, tune};

/// Cap on the output returned. `grep` and `find` pass through here, so large
/// output is the normal case, not an exception.
pub const MAX_OUTPUT_BYTES: usize = 32 * 1024;

pub fn run(policy: &SandboxPolicy, command: &str) -> Result<String, ToolError> {
    #[cfg(not(windows))]
    let outcome = run_confined(
        policy,
        Path::new("/bin/sh"),
        &["-c".to_string(), command.to_string()],
        None,
    )?;
    #[cfg(windows)]
    let outcome = {
        let (program, args) = windows_shell::invocation(command)?;
        run_confined(policy, &program, &args, None)?
    };

    let body = shape_output(&outcome.stdout, &outcome.stderr, tune::on(tune::BASH_TAIL));

    if outcome.status == 0 {
        return Ok(body);
    }

    Err(ToolError::CommandFailed {
        status: outcome.status,
        policy: failure_policy(policy, &body),
        detail: body,
    })
}

/// Windows `bash` is Windows PowerShell 5.1 (spec 4-5): the System32 image,
/// never a PATH lookup, with the script passed as UTF-16LE `-EncodedCommand`
/// so no quoting layer can reinterpret it, and UTF-8 output forced first.
#[cfg(windows)]
pub(crate) mod windows_shell {
    use crate::ToolError;
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    const PREFIX: &str =
        "[Console]::OutputEncoding=[Text.Encoding]::UTF8;$OutputEncoding=[Text.Encoding]::UTF8;";

    pub(crate) fn powershell() -> Result<PathBuf, ToolError> {
        use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
        let mut buffer = vec![0u16; 260];
        // SAFETY: the buffer length is passed.
        let length = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
        if length == 0 || length as usize >= buffer.len() {
            return Err(ToolError::Io(std::io::Error::other(
                "Windows system directory unavailable",
            )));
        }
        buffer.truncate(length as usize);
        Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer))
            .join(r"WindowsPowerShell\v1.0\powershell.exe"))
    }

    pub(crate) fn encoded(script: &str) -> String {
        use base64::Engine;
        let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    pub(crate) fn invocation(command: &str) -> Result<(PathBuf, Vec<String>), ToolError> {
        let args = [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
        ]
        .into_iter()
        .map(str::to_owned)
        .chain([encoded(&format!("{PREFIX}{command}"))])
        .collect();
        Ok((powershell()?, args))
    }
}

/// How much of the policy a failed command's message repeats. The writable
/// roots are two long absolute paths (about 250 bytes) and every failure used
/// to carry them, though a failing test run has nothing to do with the
/// sandbox. They are kept only when the output looks like a refusal, which is
/// when the model needs to know where it may write.
fn failure_policy(policy: &SandboxPolicy, body: &str) -> String {
    let full = policy.describe();
    let lowered = body.to_lowercase();
    if lowered.contains("not permitted")
        || lowered.contains("permission denied")
        || lowered.contains("read-only file system")
    {
        return full;
    }
    full.split(" (writable:").next().unwrap_or(&full).to_owned()
}

/// A note naming the program that exists, when the one asked for does not.
///
/// A shell says `python: command not found` and stops there, and the caller
/// spends a round trip discovering the name is `python3` — 4 of 12 recorded
/// runs of the repair task did exactly that, at $0.0152 a round trip. The
/// note costs about twelve tokens, so the arithmetic was obvious.
///
/// **It measured worse.** n=12 each: $0.1433 against $0.1322, with requests
/// rising from 12.8 to 13.9 and the spread widening from $0.0136 to $0.0334.
/// Telling the model about `python3` sent it somewhere it had not been going.
/// Left here, unused, with its numbers: the arithmetic is still right and the
/// measurement still says no, which is the only pair of facts worth keeping.
///
/// Only an exact prefix match on a real entry in PATH counts. A guess that
/// names something that does not exist would cost the round trip it was
/// meant to save, and then some.
#[cfg_attr(not(test), allow(dead_code))]
fn near_miss(body: &str) -> String {
    let Some(missing) = body
        .lines()
        .find_map(|line| {
            line.split(": command not found")
                .next()
                .filter(|_| line.contains(": command not found"))
        })
        .and_then(|head| head.rsplit(':').next())
        .map(str::trim)
        .filter(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
    else {
        return String::new();
    };
    let Some(path) = std::env::var_os("PATH") else {
        return String::new();
    };
    let found: Vec<String> = std::env::split_paths(&path)
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(missing) && name != missing)
        .take(4)
        .collect();
    if found.is_empty() {
        return String::new();
    }
    let mut named: Vec<String> = found;
    named.sort();
    named.dedup();
    format!("\n{missing} is missing, but {} exists.", named.join("、"))
}

/// The body returned for a command's output. Off (the default) is stdout and
/// stderr joined and cut at the cap, as before. On (`BASH_TAIL`), once the join
/// exceeds the cap, it keeps the head of stdout, the end of stdout (where a
/// test summary is printed) and the end of stderr (where a failing run says
/// why), so the lines printed last are not the ones lost.
fn shape_output(stdout: &str, stderr: &str, tail: bool) -> String {
    let stderr = if stderr.trim().is_empty() { "" } else { stderr };
    if !tail || stdout.len() + stderr.len() <= MAX_OUTPUT_BYTES {
        return truncate(&format!("{stdout}{stderr}"));
    }
    const HEAD: usize = 4 * 1024;
    const STDOUT_TAIL: usize = 12 * 1024;
    const STDERR_TAIL: usize = 4 * 1024;
    let head_end = floor_boundary(stdout, HEAD);
    let tail_start = ceil_boundary(
        stdout,
        stdout.len().saturating_sub(STDOUT_TAIL).max(head_end),
    );
    let mut out = stdout[..head_end].to_string();
    if tail_start > head_end {
        out.push_str(&format!(
            "\n[... {} bytes omitted ...]\n",
            tail_start - head_end
        ));
    }
    out.push_str(&stdout[tail_start..]);
    if !stderr.is_empty() {
        let start = ceil_boundary(stderr, stderr.len().saturating_sub(STDERR_TAIL));
        out.push_str("\nstderr (tail):\n");
        if start > 0 {
            out.push_str(&format!("[... {start} bytes omitted ...]\n"));
        }
        out.push_str(&stderr[start..]);
    }
    out.push_str(&format!(
        "\n[output exceeded {MAX_OUTPUT_BYTES} bytes and was truncated: the start and end of stdout and the end of stderr are shown. Re-run with a narrower scope if you need more.]"
    ));
    out
}

/// The largest character boundary of `s` that is at most `at`.
fn floor_boundary(s: &str, at: usize) -> usize {
    let mut end = at.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// The smallest character boundary of `s` that is at least `at`.
fn ceil_boundary(s: &str, at: usize) -> usize {
    let mut start = at.min(s.len());
    while !s.is_char_boundary(start) {
        start += 1;
    }
    start
}

/// When the output exceeds the cap, cut it at a character boundary and state
/// in the body that it was truncated. An unmarked partial result is a wrong
/// answer presented as a complete one.
fn truncate(s: &str) -> String {
    if s.len() <= MAX_OUTPUT_BYTES {
        return s.to_string();
    }
    let mut end = MAX_OUTPUT_BYTES;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[output exceeded {} bytes and was truncated here. Re-run with a narrower scope if you need more.]",
        &s[..end],
        MAX_OUTPUT_BYTES
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use polaris_sandbox::{SandboxMode, SandboxPolicy};

    fn workspace(root: &std::path::Path) -> SandboxPolicy {
        SandboxPolicy::new(SandboxMode::WorkspaceWrite, &[root.to_path_buf()]).expect("policy")
    }

    #[test]
    fn stdout_comes_back() {
        let dir = tempfile::tempdir().expect("temp dir");
        let out = run(&workspace(dir.path()), "echo hello").expect("failed");
        assert!(out.contains("hello"), "{out}");
    }

    #[test]
    fn a_failing_command_returns_its_stderr_and_its_exit_code() {
        // Returning only the exit code leaves the model unable to tell what
        // went wrong, so it repeats the same command.
        let dir = tempfile::tempdir().expect("temp dir");
        let err = run(&workspace(dir.path()), "echo failure reason >&2; exit 3")
            .expect_err("failure returned as success");
        let msg = err.to_string();
        assert!(msg.contains("failure reason"), "stderr is missing: {msg}");
        assert!(msg.contains('3'), "exit code is missing: {msg}");
    }

    #[test]
    fn an_ordinary_failure_does_not_repeat_the_writable_roots_but_a_refusal_does() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().canonicalize().expect("canonicalize");
        // A failing test run says nothing about the sandbox: the mode is enough.
        let plain = run(&workspace(&root), "echo 1 failure >&2; exit 1")
            .expect_err("failure returned as success")
            .to_string();
        assert!(plain.contains("workspace-write"), "{plain}");
        assert!(!plain.contains("writable:"), "{plain}");
        assert!(!plain.contains(root.to_str().unwrap()), "{plain}");
        // A refusal keeps the roots, which is where the model must write next.
        let refused = run(
            &workspace(&root),
            "echo 'Operation not permitted' >&2; exit 1",
        )
        .expect_err("failure returned as success")
        .to_string();
        assert!(refused.contains("writable:"), "{refused}");
        assert!(refused.contains(root.to_str().unwrap()), "{refused}");
    }

    #[test]
    fn a_write_outside_the_root_is_denied_and_the_message_names_the_policy() {
        let root = tempfile::tempdir().expect("temp dir");
        let outside = tempfile::tempdir().expect("temp dir");
        let target = outside
            .path()
            .canonicalize()
            .expect("canonicalize")
            .join("pwned.txt");

        let err = run(
            &workspace(root.path()),
            &format!("echo pwned > {}", target.display()),
        )
        .expect_err("write outside the root succeeded");

        assert!(!target.exists(), "the file was created");
        assert!(
            err.to_string().contains("workspace-write"),
            "policy is not conveyed: {err}"
        );
    }

    #[test]
    fn a_write_inside_the_root_succeeds() {
        let root = tempfile::tempdir().expect("temp dir");
        let policy = workspace(root.path());
        let target = policy.writable_roots()[0].join("ok.txt");
        run(&policy, &format!("echo ok > {}", target.display())).expect("write inside failed");
        assert!(target.exists());
    }

    #[test]
    fn oversized_output_is_truncated_and_says_so() {
        // Exercise the cap itself. A test that only checks "it wasn't
        // truncated" with short input would keep passing no matter how many
        // digits the cap changed by.
        let dir = tempfile::tempdir().expect("temp dir");
        let out = run(
            &workspace(dir.path()),
            &format!("head -c {} /dev/zero | tr '\\0' 'a'", MAX_OUTPUT_BYTES * 2),
        )
        .expect("failed");

        assert!(out.len() < MAX_OUTPUT_BYTES * 2, "not truncated");
        assert!(
            out.contains("truncated"),
            "the body doesn't say it was truncated"
        );
    }

    #[test]
    fn truncation_lands_on_a_character_boundary_of_the_input() {
        // The original assertion was `out.is_char_boundary(out.len())`. That
        // is true for any Rust `String` (`len()` is always a char boundary),
        // so it checked nothing. What actually made it pass was a side
        // effect: cutting without backing off to a boundary makes
        // `&s[..end]` panic. An implementation rewritten to avoid the panic
        // (e.g. returning empty from `get()`) or one that backs off to the
        // wrong boundary would still sail through this test even though it
        // claims to check the "boundary".
        //
        // Match the shape used on the audit-log side (the test of the same
        // name in `polaris_core::audit`). Check that the truncated body is a
        // prefix of the input, that its cut point lands on a character
        // boundary of the input, and that it comes right up to just short of
        // the cap. This targets the pure function directly rather than a
        // real command because this is a property of `truncate` itself, not
        // of the child process (the path through the child is covered
        // separately by `oversized_output_is_truncated_and_says_so`).
        //
        // "€" is 3 bytes. MAX_OUTPUT_BYTES is not a multiple of 3, so
        // cutting naively at byte MAX_OUTPUT_BYTES always lands
        // mid-character.
        let input = "€".repeat(MAX_OUTPUT_BYTES / 3 + 10);
        assert!(
            input.len() > MAX_OUTPUT_BYTES,
            "premise broken: does not exceed the cap"
        );
        assert!(
            !input.is_char_boundary(MAX_OUTPUT_BYTES),
            "premise broken: the cap lands exactly on a character boundary, so backing off would have no effect"
        );

        let out = truncate(&input);
        // The marker starts on the line after the body. The input has no
        // newline, so the first line is the body.
        let body = out.split('\n').next().expect("body is missing");

        assert!(
            input.starts_with(body),
            "the truncated body is not a prefix of the input (a different string was returned)"
        );
        assert!(
            input.is_char_boundary(body.len()),
            "the cut point does not land on a character boundary of the input: byte {}",
            body.len()
        );
        assert!(
            body.len() <= MAX_OUTPUT_BYTES,
            "returned more than the cap: {} bytes",
            body.len()
        );
        // A UTF-8 character is at most 4 bytes, so backing off to a boundary
        // moves at most 3 bytes. An implementation that cuts well short of
        // this (e.g. returning an empty string) fails here.
        assert!(
            body.len() > MAX_OUTPUT_BYTES - 4,
            "cutting well short of the cap: {} bytes",
            body.len()
        );
        assert!(
            out.contains("truncated"),
            "the body doesn't say it was truncated"
        );
    }
}

#[cfg(test)]
mod near_miss_tests {
    use super::near_miss;

    /// The shell says a name does not exist; this says which one does.
    /// Without it the caller spends a round trip finding out — measured at
    /// 4 of 12 runs of one task, at $0.0152 a round trip.
    #[test]
    fn a_missing_name_is_answered_with_the_one_that_exists() {
        let said = near_miss("/bin/sh: python: command not found");
        assert!(
            said.contains("python3"),
            "python3 is on PATH here: {said:?}"
        );
        assert!(said.contains("python is missing"));
    }

    /// Nothing is said unless a real entry on PATH starts with the missing
    /// name. A guess that names something absent costs the round trip it
    /// was meant to save.
    #[test]
    fn nothing_is_said_when_there_is_no_real_near_miss() {
        assert_eq!(near_miss("/bin/sh: zqxjkv: command not found"), "");
        assert_eq!(near_miss("some ordinary failure"), "");
        // The name itself existing is not a near miss.
        assert_eq!(near_miss("/bin/sh: : command not found"), "");
    }

    /// The name is taken from the shell's own words, and anything that is
    /// not a plain program name is left alone rather than shell-globbed.
    #[test]
    fn only_a_plain_program_name_is_looked_up() {
        assert_eq!(near_miss("/bin/sh: ../../etc/x: command not found"), "");
        assert_eq!(near_miss("/bin/sh: py thon: command not found"), "");
    }
}

#[cfg(test)]
mod shape_output_tests {
    use super::{MAX_OUTPUT_BYTES, shape_output};

    /// Head and tail markers sit at the two ends of a stdout over the cap,
    /// with a long stderr whose last line is the failure reason.
    fn long_run() -> (String, String) {
        let stdout = format!("START{}\nSUMMARY: 3 failed", "x".repeat(40_000));
        let stderr = format!("{}\nerror: the reason", "e".repeat(10_000));
        (stdout, stderr)
    }

    #[test]
    fn with_the_switch_on_the_end_of_stdout_and_of_stderr_survive() {
        let (stdout, stderr) = long_run();
        let out = shape_output(&stdout, &stderr, true);
        assert!(out.len() <= MAX_OUTPUT_BYTES, "over the cap: {}", out.len());
        assert!(out.starts_with("START"), "the head is lost");
        assert!(out.contains("SUMMARY: 3 failed"), "stdout's end is lost");
        assert!(out.contains("bytes omitted"), "no omission marker");
        assert!(out.contains("\nstderr (tail):\n"), "no stderr label");
        assert!(out.contains("error: the reason"), "stderr's end is lost");
        assert!(out.contains("truncated"), "the body does not say so");
    }

    #[test]
    fn with_the_switch_off_the_same_output_is_cut_at_the_head_as_before() {
        let (stdout, stderr) = long_run();
        let out = shape_output(&stdout, &stderr, false);
        assert!(out.len() <= MAX_OUTPUT_BYTES + 200, "{}", out.len());
        assert!(!out.contains("stderr (tail)"), "the tail form leaked");
        assert!(
            !out.contains("SUMMARY"),
            "the end survived with the switch off"
        );
        assert!(out.contains("truncated"));
    }

    #[test]
    fn output_within_the_cap_is_returned_whole_with_the_switch_on() {
        assert_eq!(shape_output("ok\n", "warn\n", true), "ok\nwarn\n");
        assert_eq!(shape_output("ok\n", "  \n", true), "ok\n");
    }

    #[test]
    fn a_multibyte_cut_lands_on_a_character_boundary() {
        // "€" is 3 bytes, so no cut at a fixed byte offset is a boundary here.
        let stdout = "€".repeat(20_000);
        let out = shape_output(&stdout, "", true);
        assert!(out.len() <= MAX_OUTPUT_BYTES, "over the cap: {}", out.len());
        assert!(out.starts_with('€') && out.contains("bytes omitted"));
    }
}

#[cfg(all(test, windows))]
mod windows_shell_tests {
    use super::windows_shell::{encoded, invocation, powershell};

    #[test]
    fn encoded_command_is_utf16le_base64_without_bom() {
        assert_eq!(encoded("a"), "YQA=");
        assert_eq!(encoded("ab"), "YQBiAA==");
        assert_eq!(encoded("abc"), "YQBiAGMA");
        assert_eq!(encoded(""), "");
        // Non-ASCII stays exact (no lossy code page in between).
        assert_eq!(encoded("日"), "5WU=");
    }

    #[test]
    fn powershell_comes_from_the_system_directory_not_path() {
        let program = powershell().unwrap();
        assert!(program.is_absolute(), "{program:?}");
        assert!(
            program
                .to_string_lossy()
                .to_lowercase()
                .ends_with(r"\system32\windowspowershell\v1.0\powershell.exe"),
            "{program:?}"
        );
        assert!(program.exists(), "{program:?}");
    }

    #[test]
    fn invocation_passes_one_encoded_script_after_fixed_flags() {
        let (program, args) = invocation("Get-ChildItem | Out-String").unwrap();
        assert_eq!(program, powershell().unwrap());
        assert_eq!(
            &args[..6],
            [
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-EncodedCommand"
            ]
        );
        assert_eq!(args.len(), 7);
        assert_eq!(
            args[6],
            encoded(
                "[Console]::OutputEncoding=[Text.Encoding]::UTF8;$OutputEncoding=[Text.Encoding]::UTF8;Get-ChildItem | Out-String"
            )
        );
    }
}
