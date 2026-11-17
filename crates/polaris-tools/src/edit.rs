//! `edit` tool. Goes through the same confined path as `write`.

use std::path::Path;

use polaris_sandbox::{Mutation, SandboxPolicy};

use crate::ToolError;

pub fn edit(
    policy: &SandboxPolicy,
    helper: &Path,
    path: &Path,
    old: &str,
    new: &str,
) -> Result<String, ToolError> {
    let mutation = Mutation::Edit {
        path: path.to_path_buf(),
        old: old.to_string(),
        new: new.to_string(),
    };
    crate::write::run_mutation(policy, helper, &mutation, path)
}

/// Bytes an excerpt may take (spec M1). It stays in every later request, and
/// tool memory never stubs an edit result, so it is kept small.
pub const EXCERPT_BYTES: usize = 3 * 1024;
const EXCERPT_LINES: usize = 60;

/// The edited lines and three on each side, read back from `path` after an
/// edit replaced the one `old` in `before`, so the model need not read the
/// file again to check the result. At most 60 lines and `EXCERPT_BYTES`; it
/// goes through `read`'s admission, so a path `read` refuses (including a
/// link to one) yields `None`, as does a place that cannot be found.
pub fn excerpt(before: &str, old: &str, new: &str, path: &Path) -> Option<String> {
    let start = before[..before.find(old)?].matches('\n').count();
    let span = new.matches('\n').count() + 1;
    let text = crate::read::read_with_budget(
        path,
        start.saturating_sub(3),
        (span + 6).min(EXCERPT_LINES),
        Some(EXCERPT_BYTES),
    )
    .ok()?;
    Some(format!("After the edit:\n{}", neutral(&text)))
}

/// `read`'s notices invite another read ("continue with offset=…"); an
/// excerpt only says where it stops.
fn neutral(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        if let Some((range, _)) = line
            .strip_prefix("(showed lines ")
            .and_then(|rest| rest.split_once(" total."))
        {
            out.push_str(&format!("(excerpt ends: lines {range})"));
        } else if let Some(n) = line
            .strip_prefix("(line ")
            .filter(|rest| rest.contains("was truncated within the line"))
            .and_then(|rest| rest.split_whitespace().next())
        {
            out.push_str(&format!("(line {n} is cut in this excerpt)"));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use polaris_sandbox::{SandboxMode, SandboxPolicy};

    use crate::edit::edit;

    /// Uses only `/bin/sh`, for the same reason as `write.rs`'s
    /// `success_helper`. A stand-in that just writes stdin straight to
    /// `target` and reports `edited`.
    fn success_helper(dir: &std::path::Path, target: &std::path::Path) -> std::path::PathBuf {
        let p = dir.join("fake-edit-helper-success");
        std::fs::write(
            &p,
            format!(
                "#!/bin/sh\nset -e\ncat > {}\necho edited\n",
                target.display()
            ),
        )
        .expect("can't write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        p
    }

    /// Discards stdin (reading it fully to avoid a deadlock) and just exits
    /// non-zero after writing a fixed reason to stderr. The actual
    /// match-count judgment (zero matches, multiple matches, how overlaps
    /// are counted) is already covered by the unit tests for
    /// `helper::apply` from Task 7. What we want to confirm here is only the
    /// wiring: that the child's stderr reaches the tool's error rather than
    /// being collapsed into a bare exit code.
    fn failure_helper(dir: &std::path::Path) -> std::path::PathBuf {
        let p = dir.join("fake-edit-helper-failure");
        std::fs::write(
            &p,
            "#!/bin/sh\ncat > /dev/null\necho 'replacement target matched in 2 places' 1>&2\nexit 1\n",
        )
        .expect("can't write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        p
    }

    #[test]
    fn an_edit_inside_the_root_succeeds_through_the_confined_helper() {
        let root = tempfile::tempdir().expect("temp dir");
        let helper_dir = tempfile::tempdir().expect("temp dir");
        let policy = SandboxPolicy::new(SandboxMode::WorkspaceWrite, &[root.path().to_path_buf()])
            .expect("policy");

        let target = policy.writable_roots()[0].join("f.txt");
        let helper = success_helper(helper_dir.path(), &target);

        let msg = edit(&policy, &helper, &target, "xxx", "yyy").expect("failed");

        // As on the write side, the stand-in helper doesn't parse JSON, so
        // what ends up in the file isn't the replacement result but the
        // serialized mutation that rode in on stdin. Confirm that both old
        // and new reached the child.
        let written = std::fs::read_to_string(&target).expect("can't read");
        assert!(
            written.contains("xxx"),
            "old did not reach the child: {written}"
        );
        assert!(
            written.contains("yyy"),
            "new did not reach the child: {written}"
        );
        assert!(!msg.trim().is_empty(), "the result description is empty");
    }

    #[test]
    fn the_excerpt_shows_the_replaced_lines_where_the_old_text_was() {
        let before = (1..=20).map(|i| format!("line {i}\n")).collect::<String>();
        let after = before.replace("line 10\n", "ten\nTEN\n");
        let file = tempfile::NamedTempFile::new().expect("temp file");
        std::fs::write(file.path(), &after).expect("write");

        let out = crate::edit::excerpt(&before, "line 10\n", "ten\nTEN\n", file.path())
            .expect("no excerpt");
        assert!(out.starts_with("After the edit:\n7\tline 7\n"), "{out}");
        assert!(out.contains("10\tten\n11\tTEN\n"), "{out}");
        assert!(
            out.contains("15\tline 14\n(excerpt ends: lines 7-15 of 21)\n"),
            "{out}"
        );
        assert!(!out.contains("continue with offset"), "{out}");
        assert!(crate::edit::excerpt(&before, "absent", "x", file.path()).is_none());
    }

    #[test]
    fn the_excerpt_is_bounded_in_bytes_even_for_one_huge_line() {
        // The edited line itself is huge, so it opens the excerpt window and
        // is cut within the line; a huge line further down only ends it.
        let huge = "x".repeat(200_000);
        let before = format!("A{huge}\ntail\n");
        let file = tempfile::NamedTempFile::new().expect("temp file");
        std::fs::write(file.path(), before.replacen('A', "B", 1)).expect("write");

        let out = crate::edit::excerpt(&before, "A", "B", file.path()).expect("no excerpt");
        let tail = out.get(out.len().saturating_sub(160)..).unwrap_or(&out);
        assert!(out.starts_with("After the edit:\n1\tBxxx"), "{tail}");
        assert!(
            out.len() < crate::edit::EXCERPT_BYTES + 200,
            "excerpt of {} bytes",
            out.len()
        );
        assert!(out.contains("(line 1 is cut in this excerpt)"), "{tail}");
        assert!(!out.contains("Use bash"), "{tail}");

        let before = format!("head\n{huge}\ntail\n");
        std::fs::write(file.path(), before.replace("head\n", "HEAD\n")).expect("write");
        let out =
            crate::edit::excerpt(&before, "head\n", "HEAD\n", file.path()).expect("no excerpt");
        assert_eq!(
            out,
            "After the edit:\n1\tHEAD\n(excerpt ends: lines 1-1 of 3)\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn no_excerpt_through_a_link_to_a_protected_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let secret = dir.path().join(".env");
        std::fs::write(&secret, "TOKEN=SECRET_VALUE\n").expect("write");
        let link = dir.path().join("settings.txt");
        std::os::unix::fs::symlink(&secret, &link).expect("symlink");

        let before = "TOKEN=old\n";
        assert!(
            crate::edit::excerpt(before, "TOKEN=old\n", "TOKEN=SECRET_VALUE\n", &link).is_none()
        );
    }

    #[test]
    fn a_failing_edit_returns_the_child_s_reason_rather_than_a_bare_exit_code() {
        // Returning just "exit 1" leaves the model unable to tell what to
        // fix, so it repeats the same failure — wasting a round trip and
        // tokens.
        let root = tempfile::tempdir().expect("temp dir");
        let helper_dir = tempfile::tempdir().expect("temp dir");
        let policy = SandboxPolicy::new(SandboxMode::WorkspaceWrite, &[root.path().to_path_buf()])
            .expect("policy");
        let helper = failure_helper(helper_dir.path());

        let target = policy.writable_roots()[0].join("f.txt");

        let err = edit(&policy, &helper, &target, "xxx", "yyy")
            .expect_err("the failure helper succeeded");
        assert!(
            err.to_string().contains("2 places"),
            "the reason is not conveyed: {err}"
        );
    }
}
