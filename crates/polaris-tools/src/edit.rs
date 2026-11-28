//! `edit` tool. Goes through the same confined path as `write`.

use std::path::Path;

use polaris_sandbox::{Mutation, SandboxPolicy};

use crate::{ToolError, read};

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

/// Longest candidate list an edit error carries (`EDIT_HINT`).
const HINT_BYTES: usize = 1500;

/// `edit`, and when `hint` is set and `old` matched nothing, the places the
/// first line of `old` does occur in the file, so the retry needs no read.
/// `hint` is the caller's say that this process may read the file; a
/// boundary that keeps reads in the child passes `false`.
pub fn edit_hinted(
    policy: &SandboxPolicy,
    helper: &Path,
    path: &Path,
    old: &str,
    new: &str,
    hint: bool,
) -> Result<String, ToolError> {
    hint_on_miss(edit(policy, helper, path, old, new), path, old, hint)
}

/// Appends `hint_for` to a not-found failure of `old`; other results pass.
fn hint_on_miss(
    result: Result<String, ToolError>,
    path: &Path,
    old: &str,
    hint: bool,
) -> Result<String, ToolError> {
    match result {
        Err(ToolError::MutationFailed {
            path: shown,
            detail,
        }) if hint && detail.contains("the replacement target was not found") => {
            let extra = read::text_for_edit(path)
                .map(|text| hint_for(&text, old))
                .unwrap_or_default();
            Err(ToolError::MutationFailed {
                path: shown,
                detail: format!("{detail}{extra}"),
            })
        }
        other => other,
    }
}

/// Up to three places where the first non-blank line of `old`, trimmed,
/// occurs in `text`, each with its line and one on either side. Empty when
/// there is none to show.
pub fn hint_for(text: &str, old: &str) -> String {
    let Some(needle) = old.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return String::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let hits: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains(needle))
        .map(|(index, _)| index)
        .collect();
    if hits.is_empty() {
        return String::new();
    }
    let mut out = format!(
        "\nThe first line of old, {needle:?}, occurs in {} place(s). Nearest:\n",
        hits.len()
    );
    for &index in hits.iter().take(3) {
        let from = index.saturating_sub(1);
        let to = (index + 2).min(lines.len());
        for (offset, line) in lines[from..to].iter().enumerate() {
            out.push_str(&format!("{}\t{line}\n", from + offset + 1));
        }
    }
    let mut end = out.len().min(HINT_BYTES);
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out
}

/// The `edits` of a batch call (`EDIT_BATCH`): `None` for a single edit, and
/// always `None` when the switch is off, in which case the field is not read.
pub fn batch_from(
    arguments: &serde_json::Value,
    enabled: bool,
) -> Result<Option<Vec<(String, String)>>, String> {
    let edits = match arguments.get("edits") {
        Some(edits) if enabled && !edits.is_null() => edits,
        _ => return Ok(None),
    };
    // Models fill every field of the schema, so an empty string or array
    // stands for a field they did not mean to pass.
    let given = |key: &str| arguments[key].as_str().is_some_and(|s| !s.is_empty());
    if edits.as_array().is_some_and(|items| items.is_empty()) && given("old") {
        return Ok(None);
    }
    if given("old") || given("new") {
        return Err("pass either old and new, or edits, not both".to_string());
    }
    let items = edits
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or_else(|| "edits must be a non-empty array of {old, new} objects".to_string())?;
    items
        .iter()
        .enumerate()
        .map(
            |(index, item)| match (item["old"].as_str(), item["new"].as_str()) {
                (Some(old), Some(new)) => Ok((old.to_string(), new.to_string())),
                _ => Err(format!("edits[{index}] needs string old and new")),
            },
        )
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// `text` with each pair applied in order, each replacing the one occurrence
/// of its `old` in the text so far. A pair that does not match exactly once
/// fails the whole batch, and the error names its index.
pub fn apply_pairs(text: &str, pairs: &[(String, String)]) -> Result<String, String> {
    let mut out = text.to_string();
    for (index, (old, new)) in pairs.iter().enumerate() {
        match occurrences(&out, old) {
            1 => out = out.replacen(old.as_str(), new, 1),
            0 => {
                return Err(format!(
                    "edits[{index}]: the replacement target was not found; no edit was applied"
                ));
            }
            n => {
                return Err(format!(
                    "edits[{index}]: {n} occurrences of the replacement target; no edit was applied. Pass a string that resolves to exactly one occurrence"
                ));
            }
        }
    }
    Ok(out)
}

/// Overlapping occurrences, the count `polaris_sandbox`'s single edit uses,
/// so a batch judges each pair by the same rule.
fn occurrences(haystack: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    (0..haystack.len())
        .filter(|&at| haystack.is_char_boundary(at) && haystack[at..].starts_with(needle))
        .count()
}

/// What a batch changed: the message for the model, and the text before and
/// after, so the caller can show the diff.
pub struct Batch {
    pub message: String,
    pub before: String,
    pub after: String,
}

/// Applies `pairs` to `path` as one write. The pairs are checked in memory
/// first, so a failing pair writes nothing at all.
pub fn edit_batch(
    policy: &SandboxPolicy,
    helper: &Path,
    path: &Path,
    pairs: &[(String, String)],
) -> Result<Batch, ToolError> {
    let before = read::text_for_edit(path)?;
    let after = apply_pairs(&before, pairs).map_err(|detail| ToolError::MutationFailed {
        path: path.display().to_string(),
        detail,
    })?;
    let written = crate::write::write(policy, helper, path, &after)?;
    Ok(Batch {
        message: format!("applied {} edits; {written}", pairs.len()),
        before,
        after,
    })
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

/// These run no helper process, so they pass on Windows as well.
#[cfg(test)]
mod batch_and_hint_tests {
    use super::*;
    use polaris_sandbox::{SandboxMode, SandboxPolicy};

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(old, new)| (old.to_string(), new.to_string()))
            .collect()
    }

    const CODE: &str = "fn a() {\n    let x = 1;\n}\nfn b() {\n    let x = 2;\n}\nfn c() {\n    let x = 3;\n}\nfn d() {\n    let x = 4;\n}\n";

    #[test]
    fn the_hint_names_up_to_three_places_with_one_line_either_side() {
        let hint = hint_for(CODE, "let x\n");
        assert!(hint.contains("occurs in 4 place(s)"), "{hint}");
        assert!(hint.contains("1\tfn a() {"), "{hint}");
        assert!(hint.contains("2\t    let x = 1;"), "{hint}");
        assert!(hint.contains("8\t    let x = 3;"), "{hint}");
        assert!(hint.contains("9\t}"), "{hint}");
        // The fourth place is not shown.
        assert!(!hint.contains("11\t"), "{hint}");
        assert!(hint.len() <= HINT_BYTES, "{} bytes", hint.len());
    }

    #[test]
    fn no_hint_when_the_first_line_occurs_nowhere() {
        assert_eq!(hint_for(CODE, "zzz qqq\n"), "");
        assert_eq!(hint_for(CODE, "  \n\n"), "");
    }

    #[test]
    fn the_hint_is_capped_and_cut_on_a_character_boundary() {
        // Three windows of three long lines are about 5 KB, so the cap bites.
        let long = format!("{} target line\n", "€".repeat(300));
        let hint = hint_for(&long.repeat(10), "target line");
        assert!(hint.len() <= HINT_BYTES, "{} bytes", hint.len());
        assert!(hint.contains("target line"), "{hint}");
    }

    #[test]
    fn a_miss_gets_the_hint_only_when_asked_and_only_for_not_found() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("f.rs");
        std::fs::write(&file, CODE).expect("write");
        let miss = || {
            Err(ToolError::MutationFailed {
                path: file.display().to_string(),
                detail: "the replacement target was not found in f.rs".into(),
            })
        };
        let hinted = hint_on_miss(miss(), &file, "let x = 2;\nextra\n", true)
            .expect_err("a miss stayed a success");
        assert!(hinted.to_string().contains("Nearest:"), "{hinted}");
        assert!(hinted.to_string().contains("5\t    let x = 2;"), "{hinted}");
        let plain = hint_on_miss(miss(), &file, "let x = 2;\nextra\n", false)
            .expect_err("a miss stayed a success");
        assert!(!plain.to_string().contains("Nearest"), "{plain}");
        let other = hint_on_miss(
            Err(ToolError::MutationFailed {
                path: "f".into(),
                detail: "2 occurrences of the replacement target".into(),
            }),
            &file,
            "let x = 2;",
            true,
        )
        .expect_err("a miss stayed a success");
        assert!(!other.to_string().contains("Nearest"), "{other}");
    }

    #[test]
    fn a_batch_applies_each_pair_in_order_to_the_result_so_far() {
        let out = apply_pairs(
            "alpha\nbeta\n",
            &pairs(&[("alpha", "one"), ("one", "uno"), ("beta", "two")]),
        )
        .expect("batch failed");
        assert_eq!(out, "uno\ntwo\n");
    }

    #[test]
    fn a_pair_not_matching_exactly_once_fails_the_batch_at_its_index() {
        let text = "x\nx\nbeta\n";
        let many = apply_pairs(text, &pairs(&[("beta", "b"), ("x", "y")])).unwrap_err();
        assert!(
            many.starts_with("edits[1]:") && many.contains("2 occurrences"),
            "{many}"
        );
        let none = apply_pairs(text, &pairs(&[("beta", "b"), ("gamma", "c")])).unwrap_err();
        assert!(
            none.starts_with("edits[1]:") && none.contains("not found"),
            "{none}"
        );
    }

    #[test]
    fn occurrences_count_overlaps_as_the_single_edit_does() {
        assert_eq!(occurrences("aaa", "aa"), 2);
        assert_eq!(occurrences("aaa", ""), 0);
        assert_eq!(occurrences("€€", "€"), 2);
    }

    #[test]
    fn batch_arguments_are_read_only_when_the_switch_is_on() {
        let batch = serde_json::json!({"path": "f", "edits": [{"old": "a", "new": "b"}]});
        assert_eq!(batch_from(&batch, true), Ok(Some(pairs(&[("a", "b")]))));
        assert_eq!(batch_from(&batch, false), Ok(None));
        let single = serde_json::json!({"path": "f", "old": "a", "new": "b"});
        assert_eq!(batch_from(&single, true), Ok(None));
    }

    /// gpt-6.2-sol sent `"old": "", "new": ""` beside `edits` on every batch
    /// call, and `"edits": []` would be the same filler on a single edit.
    #[test]
    fn empty_filler_fields_are_not_values() {
        let batch = serde_json::json!({"path": "f", "old": "", "new": "", "edits": [{"old": "a", "new": "b"}]});
        assert_eq!(batch_from(&batch, true), Ok(Some(pairs(&[("a", "b")]))));
        let single = serde_json::json!({"path": "f", "old": "a", "new": "", "edits": []});
        assert_eq!(batch_from(&single, true), Ok(None));
    }

    #[test]
    fn a_malformed_batch_says_what_is_wrong() {
        let both = serde_json::json!({"old": "a", "new": "b", "edits": [{"old": "a", "new": "b"}]});
        assert!(batch_from(&both, true).unwrap_err().contains("not both"));
        let empty = serde_json::json!({"edits": []});
        assert!(batch_from(&empty, true).unwrap_err().contains("non-empty"));
        let partial = serde_json::json!({"edits": [{"old": "a"}]});
        assert_eq!(
            batch_from(&partial, true).unwrap_err(),
            "edits[0] needs string old and new"
        );
    }

    #[test]
    fn a_failing_batch_writes_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("f.txt");
        std::fs::write(&target, "keep\n").expect("write");
        let policy = SandboxPolicy::new(SandboxMode::WorkspaceWrite, &[dir.path().to_path_buf()])
            .expect("policy");
        // The helper is never launched when a pair fails, so a missing one
        // shows that the check ran before any write.
        let err = edit_batch(
            &policy,
            Path::new("/nonexistent/helper"),
            &target,
            &pairs(&[("keep", "kept"), ("absent", "x")]),
        )
        .err()
        .expect("the batch succeeded");
        assert!(err.to_string().contains("edits[1]"), "{err}");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "keep\n");
    }
}
