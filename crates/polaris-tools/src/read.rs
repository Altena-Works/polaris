//! read tool. Line numbers are attached to the output so the model can
//! point at a location as path:line.

use std::path::Path;

use crate::{ToolError, path_policy};

/// Maximum number of bytes a read is allowed. Generous enough to be more
/// than sufficient for any real source file (even the largest `.rs` file in
/// this repository is under 35 KB), while staying three orders of magnitude
/// below the scale at which an accident (a device file or a huge file
/// pointed to by mistake) crashes the harness (observed: 2.26 GB in 4
/// seconds for `/dev/zero`).
pub const MAX_READ_BYTES: u64 = 5 * 1024 * 1024;

/// Default number of lines used when the model omits `limit`.
///
/// If the caller (`polaris_core::agent::dispatch`) hardcoded 2000 on the
/// spot, the place that decides how many lines to stop at would be
/// separated from the place that announces the stop. Putting the default
/// here keeps it handled in the same file as the truncation notice below.
pub const DEFAULT_LIMIT: usize = 2000;

/// Maximum number of bytes the rendered output is allowed to reach,
/// independent of `limit`.
///
/// `MAX_READ_BYTES` bounds the file this is willing to open at all, but
/// says nothing about how many of `limit`'s requested lines actually make
/// it into the response — a model that passes an unusually large `limit`
/// against a file close to that 5 MiB ceiling would otherwise get the
/// whole thing back in one call, unbounded by anything but the file's own
/// size. `bash` already holds its output to a byte cap
/// (`crate::bash::MAX_OUTPUT_BYTES`) for the same reason; this is that
/// same shape applied here. Set well above `DEFAULT_LIMIT`'s typical
/// output (this repository's own source files run at most tens of KB) so
/// ordinary reads are never affected, and well below `MAX_READ_BYTES` so
/// the worst case (an explicit huge `limit` against a file near the size
/// ceiling) is actually bounded rather than merely less likely.
pub const MAX_READ_OUTPUT_BYTES: usize = 1024 * 1024;

/// A directory listing only inspects direct children.  This keeps discovery
/// useful without turning `read` into an unbounded recursive traversal.
pub const MAX_DIRECTORY_ENTRIES: usize = 10_000;

const DIRECTORY_NOTICE_RESERVE: usize = 256;

/// `offset` is a 0-based line number; `limit` is the number of lines to
/// return. The line numbers in the output are 1-based.
/// Largest output a child's read may return under `child-read-cap` (P12).
pub const CHILD_OUTPUT_BYTES: usize = 64 * 1024;

pub fn read(path: &Path, offset: usize, limit: usize) -> Result<String, ToolError> {
    read_with_child_cap(path, offset, limit, false)
}

/// `read`, held to the child cap when `child_cap` (`child-read-cap`, P12): the
/// output is at most 64 KB, or `POLARIS_READ_OUTPUT_BYTES` when that is smaller.
/// The notice that a cut-short read leaves names the `offset` to continue from.
/// Off, this is `read`.
pub fn read_with_child_cap(
    path: &Path,
    offset: usize,
    limit: usize,
    child_cap: bool,
) -> Result<String, ToolError> {
    let budget = std::env::var("POLARIS_READ_OUTPUT_BYTES")
        .ok()
        .map(|value| {
            value
                .parse::<usize>()
                .ok()
                .filter(|n| (1024..=MAX_READ_OUTPUT_BYTES).contains(n))
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "POLARIS_READ_OUTPUT_BYTES must be between 1024 and 1048576",
                    )
                })
        })
        .transpose()?;
    let budget = if child_cap {
        Some(budget.map_or(CHILD_OUTPUT_BYTES, |n| n.min(CHILD_OUTPUT_BYTES)))
    } else {
        budget
    };
    read_with_budget(path, offset, limit, budget)
}

pub(crate) fn read_with_budget(
    path: &Path,
    offset: usize,
    limit: usize,
    budget: Option<usize>,
) -> Result<String, ToolError> {
    read_impl(path, offset, limit, budget, false)
}

/// 隔離helper専用。本文は開いたFDの型と実読取上限でも制限する。
pub(crate) fn read_isolated(
    path: &Path,
    offset: usize,
    limit: usize,
    budget: usize,
) -> Result<String, ToolError> {
    read_impl(path, offset, limit, Some(budget), true)
}

/// `read` with `mode=outline` (request economy M3): the same admission as a
/// full read, then only the file's structure (`crate::outline`). A
/// directory is listed exactly as with a full read; a file past
/// `MAX_READ_BYTES` is reported by its size without being read.
pub fn outline(path: &Path) -> Result<String, ToolError> {
    match admit(path, false) {
        Ok(Admitted::Text(body)) => Ok(crate::outline::render(path, &body)),
        // As a full read lists it, honoring `POLARIS_READ_OUTPUT_BYTES`.
        Ok(Admitted::Directory) => read(path, 0, DEFAULT_LIMIT),
        Err(ToolError::TooLarge { actual, limit, .. }) => Ok(format!(
            "{}\n({actual} bytes, over the {limit} byte read limit; not outlined)\n",
            crate::outline::HEADER
        )),
        Err(error) => Err(error),
    }
}

/// The text of a file as `read` admits it, for an edit that checks its own
/// match against the file. A directory is not a file here.
pub fn text_for_edit(path: &Path) -> Result<String, ToolError> {
    match admit(path, false)? {
        Admitted::Text(body) => Ok(body),
        Admitted::Directory => Err(ToolError::NotAFile(path.display().to_string())),
    }
}

/// What a path admitted for reading turned out to be.
enum Admitted {
    Directory,
    Text(String),
}

/// The admission every read goes through: the protected-path denial (also
/// for a link's target), Windows spelling, the type and size from metadata
/// before any content is read, then the body itself.
fn admit(path: &Path, bounded: bool) -> Result<Admitted, ToolError> {
    if path_policy::is_denied(path) {
        return Err(ToolError::PathDenied(path.display().to_string()));
    }
    // A symlink slips past `is_denied`'s string comparison. Resolve where
    // it points and run the same judgment on that too, to close the gap. A
    // nonexistent path fails to normalize, but that's treated as an
    // ordinary I/O error, not a "denial". Misreporting a typo'd path as
    // "can't read because it's a secret file" would send the model in the
    // wrong direction.
    if let Ok(real) = std::fs::canonicalize(path)
        && path_policy::is_denied(&real)
    {
        return Err(ToolError::PathDenied(path.display().to_string()));
    }
    #[cfg(windows)]
    windows_admission::spelling(path)?;

    // `read_to_string` loads everything into memory without checking size
    // or type. If pointed at a device file (`/dev/zero`, etc.) or a FIFO,
    // the read never finishes and resident memory grows without bound.
    // Check the type and size from the metadata first, and deny even a
    // regular file without reading any of its content if it's over the cap.
    let meta = std::fs::metadata(path).map_err(missing_path_error)?;
    if meta.is_dir() {
        return Ok(Admitted::Directory);
    }
    if !meta.is_file() {
        return Err(ToolError::NotAFile(path.display().to_string()));
    }
    if meta.len() > MAX_READ_BYTES {
        return Err(ToolError::TooLarge {
            path: path.display().to_string(),
            limit: MAX_READ_BYTES,
            actual: meta.len(),
        });
    }

    #[cfg(windows)]
    let body = {
        let _ = bounded;
        windows_admission::read_opened(path, MAX_READ_BYTES)?
    };
    #[cfg(not(windows))]
    let body = if bounded {
        crate::isolated_read::bounded_text(path, MAX_READ_BYTES)?
    } else {
        std::fs::read_to_string(path)?
    };
    Ok(Admitted::Text(body))
}

fn read_impl(
    path: &Path,
    offset: usize,
    limit: usize,
    budget: Option<usize>,
    bounded: bool,
) -> Result<String, ToolError> {
    let output_cap = budget.unwrap_or(MAX_READ_OUTPUT_BYTES);
    let body = match admit(path, bounded)? {
        Admitted::Directory => return read_directory(path, offset, limit, output_cap),
        Admitted::Text(body) => body,
    };

    // An empty file, limit=0, and an offset past the total line count are
    // all alike in that "there are zero target lines", but they mean
    // completely different things to the model. Collapsing all three into
    // `Ok("")` would make a call that simply moved offset past EOF look
    // like "the file was empty" — the shape this milestone repeated the
    // most, out of all the failures dressed up as success.
    if body.is_empty() {
        return Ok("(empty file)".to_string());
    }

    let lines: Vec<&str> = body.lines().collect();
    let total = lines.len();

    if limit == 0 {
        return Ok("(0 lines: limit is 0)".to_string());
    }
    if offset >= total {
        return Ok(format!(
            "(0 lines: offset {offset} is past the total {total} lines)"
        ));
    }

    let mut out = String::new();
    // Tracks the 1-based index of the last line actually written, so the
    // notice below can report the true stopping point regardless of
    // whether `limit` or `MAX_READ_OUTPUT_BYTES` is what stopped it —
    // `end` used to be derived purely from `offset`/`limit` and would have
    // claimed lines were shown that the byte cap had actually left out.
    let mut last_included = offset;
    for (i, line) in lines.iter().enumerate().skip(offset).take(limit) {
        let rendered = format!("{}\t{}\n", i + 1, line);
        // Always emit at least one line even if it alone exceeds the cap.
        // Returning "truncated" without showing any content leaves the
        // model with no next move at all — the same principle `bash` and
        // the skill tool's candidate list already apply to their own caps.
        if last_included > offset && out.len() + rendered.len() > output_cap {
            break;
        }
        if budget.is_some() && last_included == offset && rendered.len() > output_cap {
            let mut end = output_cap;
            while !rendered.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&rendered[..end]);
            out.push_str(&format!(
                "\n(line {} was truncated within the line by the experimental byte budget. Use bash with a bounded extraction for the remainder; read offset only advances whole lines.)\n", i + 1
            ));
            last_included = i + 1;
            break;
        }
        out.push_str(&rendered);
        last_included = i + 1;
    }

    // Output that happens to return exactly `limit` lines can't be
    // distinguished from output where the file simply ends there versus
    // output where this stopped partway through. The default `limit` takes
    // effect even when the model doesn't specify one, so the model can end
    // up believing it "read everything" without even knowing it was
    // truncated — an unmarked partial answer is a wrong answer presented as
    // a complete one. Apply the same standard here that the skill body and
    // search results already hold to.
    if last_included < total {
        out.push_str(&format!(
            "(showed lines {}-{last_included} of {total} total. continue with offset={last_included}.)\n",
            offset + 1
        ));
    }
    Ok(out)
}

/// Windows read admission (spec 4-5): the path as spelled, and the file the
/// opened handle actually reaches, must both pass. The body is read from that
/// same handle, never by reopening the path.
#[cfg(windows)]
mod windows_admission {
    use super::*;
    use std::io::Read;
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use std::path::{Component, PathBuf, Prefix};

    /// Refuse alias spellings before anything is opened: device, UNC and
    /// `\\?\` / `\\.\` prefixes, and any component Windows would rewrite
    /// (alternate data streams, trailing dots or spaces, device names,
    /// wildcard or control characters).
    pub(super) fn spelling(path: &Path) -> Result<(), ToolError> {
        let denied = || ToolError::PathDenied(path.display().to_string());
        for component in path.components() {
            match component {
                Component::Prefix(prefix) if !matches!(prefix.kind(), Prefix::Disk(_)) => {
                    return Err(denied());
                }
                Component::Normal(name) => {
                    polaris_auth::protection::validate_windows_component(name)
                        .map_err(|_| denied())?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Open once, re-judge the normalized final name (this also resolves
    /// links, junctions and 8.3 short names), then read from the handle.
    pub(super) fn read_opened(path: &Path, cap: u64) -> Result<String, ToolError> {
        let file = std::fs::File::open(path).map_err(missing_path_error)?;
        if path_policy::is_denied(&final_path(&file)?) {
            return Err(ToolError::PathDenied(path.display().to_string()));
        }
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(ToolError::NotAFile(path.display().to_string()));
        }
        let mut bytes = Vec::new();
        file.take(cap + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > cap {
            return Err(ToolError::TooLarge {
                path: path.display().to_string(),
                limit: cap,
                actual: bytes.len() as u64,
            });
        }
        String::from_utf8(bytes).map_err(|_| {
            ToolError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            ))
        })
    }

    fn final_path(file: &std::fs::File) -> std::io::Result<PathBuf> {
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
        };
        let mut buffer = vec![0u16; 1024];
        loop {
            // SAFETY: the buffer length is passed and the handle is open.
            let length = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
                )
            } as usize;
            if length == 0 {
                return Err(std::io::Error::last_os_error());
            }
            if length < buffer.len() {
                buffer.truncate(length);
                return Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer)));
            }
            if length > 32_768 {
                return Err(std::io::Error::other("final path exceeds bound"));
            }
            buffer.resize(length + 1, 0);
        }
    }
}

fn missing_path_error(error: std::io::Error) -> ToolError {
    missing_path_error_with(error, crate::tune::on(crate::tune::FIND_PATH))
}

/// The not-found hint names the search that finds a path in one round trip
/// (`find_path`, `POLARIS_TUNE=find-path`) or the older one-level-per-read.
fn missing_path_error_with(error: std::io::Error, find_path: bool) -> ToolError {
    if error.kind() == std::io::ErrorKind::NotFound {
        let hint = if find_path {
            "use one find command (bash) or read the parent directory to discover available files"
        } else {
            "read an existing parent directory to discover available files"
        };
        return ToolError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{error}; {hint}"),
        ));
    }
    ToolError::Io(error)
}

struct DirectoryEntry {
    name: std::ffi::OsString,
    kind: &'static str,
}

/// List only immediate, policy-allowed children. `DirEntry::file_type`
/// describes a link itself, so this does not reveal or follow a child
/// symlink's target.
fn read_directory(
    path: &Path,
    offset: usize,
    limit: usize,
    output_cap: usize,
) -> Result<String, ToolError> {
    let mut entries = Vec::new();
    let mut scanned = 0usize;
    // `read_impl` has already checked this canonical directory itself. Keep
    // it so children reached through an allowed-looking directory symlink
    // are judged against both spellings, without resolving any child.
    let canonical_parent = std::fs::canonicalize(path)?;
    for entry in std::fs::read_dir(path)? {
        if scanned == MAX_DIRECTORY_ENTRIES {
            break;
        }
        scanned += 1;
        let entry = entry?;
        let name = entry.file_name();
        // The child path is used only for the existing lexical policy check;
        // never canonicalize a child, which could follow a symlink target.
        if path_policy::is_denied(&path.join(Path::new(&name)))
            || path_policy::is_denied(&canonical_parent.join(Path::new(&name)))
        {
            continue;
        }
        let file_type = entry.file_type()?;
        let kind = if file_type.is_dir() {
            "directory"
        } else if file_type.is_file() {
            "file"
        } else if file_type.is_symlink() {
            "symlink"
        } else {
            "other"
        };
        entries.push(DirectoryEntry { name, kind });
    }
    // Hitting the scan ceiling is intentionally treated as incomplete even
    // when the directory happens to contain exactly that many entries: doing
    // so avoids an extra probe and never claims a complete listing we cannot
    // prove is complete.
    let incomplete = scanned == MAX_DIRECTORY_ENTRIES;
    entries.sort_by(|left, right| left.name.cmp(&right.name));

    if entries.is_empty() {
        return if incomplete {
            Ok(directory_incomplete_notice())
        } else {
            Ok("(empty directory)".to_string())
        };
    }
    if limit == 0 {
        return Ok("(0 entries: limit is 0)".to_string());
    }
    if offset >= entries.len() {
        let suffix = if incomplete {
            "; listing is incomplete"
        } else {
            ""
        };
        return Ok(format!(
            "(0 entries: offset {offset} is past the {} discovered entries{suffix})",
            entries.len()
        ));
    }

    let end = offset.saturating_add(limit).min(entries.len());
    let mut out = String::new();
    let mut last_included = offset;
    for (index, entry) in entries.iter().enumerate().take(end).skip(offset) {
        // JSON is an unambiguous, control-character-safe representation of a
        // filename. It only exposes the child name, never its full path.
        let name = serde_json::to_string(&entry.name.to_string_lossy())
            .expect("string serialization cannot fail");
        let rendered = format!("{}\t{}\t{name}\n", index + 1, entry.kind);
        // Reserve notice room for every listing. A byte cap can interrupt
        // even a range that otherwise ends at the last discovered entry.
        if out.len() + rendered.len() + DIRECTORY_NOTICE_RESERVE > output_cap {
            if out.is_empty() {
                return Err(ToolError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "directory entry name exceeds the output byte cap; increase POLARIS_READ_OUTPUT_BYTES or read a narrower directory",
                )));
            }
            break;
        }
        out.push_str(&rendered);
        last_included = index + 1;
    }

    if last_included < end {
        append_directory_notice(
            &mut out,
            output_cap,
            &format!(
                "(directory output reached the byte cap; continue with offset={last_included}.)\n"
            ),
        );
    } else if last_included < entries.len() {
        append_directory_notice(
            &mut out,
            output_cap,
            &format!(
                "(showed entries {}-{last_included} of {} discovered. continue with offset={last_included}.)\n",
                offset + 1,
                entries.len()
            ),
        );
    }
    if incomplete {
        append_directory_notice(&mut out, output_cap, &directory_incomplete_notice());
    }
    Ok(out)
}

/// How many bytes of small files a directory read may also show.
pub const DIRECTORY_CONTENT_BYTES: u64 = 32 * 1024;

/// The immediate regular files of `dir`, in name order, each in full while
/// they fit `budget` bytes together; a file that does not fit is skipped and
/// counted. Saves the round trip that follows a listing, without letting a
/// large tree into the context: a bigger file still takes its own `read`.
pub fn small_files(dir: &Path, budget: u64) -> String {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return String::new();
    };
    // `DirEntry::file_type` does not follow a symlink, so only real files count.
    let mut files: Vec<_> = entries
        .flatten()
        .take(MAX_DIRECTORY_ENTRIES)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| Some((entry.file_name(), entry.metadata().ok()?.len())))
        .collect();
    files.sort();
    let (mut left, mut shown, mut skipped) = (budget, String::new(), 0usize);
    for (name, len) in files {
        if len == 0 {
            continue;
        }
        if len > left {
            skipped += 1;
            continue;
        }
        // `read` repeats the denial checks for the child and numbers its lines.
        match read(&dir.join(&name), 0, DEFAULT_LIMIT) {
            Ok(text) => {
                left -= len;
                shown.push_str(&format!("\n== {} ==\n{text}", name.to_string_lossy()));
            }
            Err(ToolError::PathDenied(_)) => {}
            Err(_) => skipped += 1,
        }
    }
    if shown.is_empty() {
        return String::new();
    }
    if skipped > 0 {
        shown.push_str(&format!(
            "({skipped} more files not shown; read them one by one.)\n"
        ));
    }
    format!("\nSmall files in full:{shown}")
}

fn directory_incomplete_notice() -> String {
    format!(
        "(directory listing incomplete after scanning {MAX_DIRECTORY_ENTRIES} entries; read a narrower directory.)\n"
    )
}

fn append_directory_notice(out: &mut String, output_cap: usize, notice: &str) {
    let available = output_cap.saturating_sub(out.len());
    if notice.len() <= available {
        out.push_str(notice);
        return;
    }
    let mut end = available;
    while end > 0 && !notice.is_char_boundary(end) {
        end -= 1;
    }
    out.push_str(&notice[..end]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fixture(lines: &[&str]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().expect("can't create temp file");
        for l in lines {
            writeln!(f, "{l}").expect("can't write");
        }
        f.flush().expect("can't flush");
        f
    }

    #[test]
    fn harness_credentials_are_denied_directly_and_through_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let store = root.path().join(".polaris");
        std::fs::create_dir(&store).unwrap();
        for name in [
            "auth.json",
            "api_key.json",
            "decision_keys.json",
            "auth.json.tmp",
            "api_key.json.tmp",
            "decision_keys.json.tmp",
        ] {
            let path = store.join(name);
            std::fs::write(&path, "DUMMY_SECRET_SENTINEL").unwrap();
            assert!(matches!(
                read(&path, 0, 20),
                Err(crate::ToolError::PathDenied(_))
            ));
            #[cfg(unix)]
            {
                let alias = root.path().join(format!("alias-{name}"));
                std::os::unix::fs::symlink(&path, &alias).unwrap();
                assert!(matches!(
                    read(&alias, 0, 20),
                    Err(crate::ToolError::PathDenied(_))
                ));
            }
        }
        let ordinary = root.path().join("auth.json");
        std::fs::write(&ordinary, "ordinary config").unwrap();
        assert!(read(&ordinary, 0, 20).unwrap().contains("ordinary config"));
    }

    #[test]
    fn numbers_lines_from_one() {
        let f = fixture(&["alpha", "beta"]);
        let out = read(f.path(), 0, 100).expect("can't read");
        assert_eq!(out, "1\talpha\n2\tbeta\n");
    }

    #[test]
    fn honors_offset_and_limit() {
        let f = fixture(&["a", "b", "c", "d"]);
        let out = read(f.path(), 1, 2).expect("can't read");
        assert_eq!(
            out,
            "2\tb\n3\tc\n(showed lines 2-3 of 4 total. continue with offset=3.)\n"
        );
    }

    #[test]
    fn a_truncated_read_says_where_it_stopped_and_how_to_continue() {
        // Output stopped by limit and output where the file simply ends
        // there must not come back in the same shape. The stopped case
        // states that it stopped and how to continue.
        let f = fixture(&["a", "b", "c", "d", "e"]);
        let out = read(f.path(), 0, 2).expect("can't read");
        assert_eq!(
            out,
            "1\ta\n2\tb\n(showed lines 1-2 of 5 total. continue with offset=2.)\n"
        );
    }

    #[test]
    fn a_read_that_reaches_the_end_says_nothing_extra() {
        // If output that reached the last line got a truncation notice
        // attached, that would become a wrong answer saying "there's more
        // to come". Pin down both sides of the boundary.
        let f = fixture(&["a", "b", "c"]);
        assert_eq!(
            read(f.path(), 0, 3).expect("can't read"),
            "1\ta\n2\tb\n3\tc\n"
        );
        assert_eq!(read(f.path(), 2, 1).expect("can't read"), "3\tc\n");
        assert_eq!(
            read(f.path(), 0, 100).expect("can't read"),
            "1\ta\n2\tb\n3\tc\n"
        );
    }

    #[test]
    fn the_default_limit_truncates_and_says_so() {
        // The default that takes effect when the model omits limit. Since
        // it wasn't specified, this wording is the model's only way to
        // learn it was truncated.
        let lines: Vec<String> = (0..DEFAULT_LIMIT + 5)
            .map(|i| format!("line {i}"))
            .collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let f = fixture(&refs);

        let out = read(f.path(), 0, DEFAULT_LIMIT).expect("can't read");
        assert!(
            out.ends_with(&format!(
                "(showed lines 1-{DEFAULT_LIMIT} of {} total. continue with offset={DEFAULT_LIMIT}.)\n",
                DEFAULT_LIMIT + 5
            )),
            "doesn't say it was truncated by the default limit: {}",
            &out[out.len().saturating_sub(160)..]
        );
    }

    #[test]
    fn refuses_denied_paths() {
        let err = read(std::path::Path::new("/home/u/.ssh/id_rsa"), 0, 100)
            .expect_err("should be denied");
        assert!(matches!(err, ToolError::PathDenied(_)));
    }

    #[test]
    #[cfg(unix)]
    fn refuses_symlink_to_denied_target() {
        // Create an entity that mimics a denied directory, and put a
        // symlink to it somewhere else (under a filename that looks
        // harmless). `is_denied` only looks at the path string, so unless
        // the link is followed to resolve the real entity before judging,
        // it slips through.
        let dir = tempfile::tempdir().expect("can't create temp dir");
        let ssh_dir = dir.path().join(".ssh");
        std::fs::create_dir(&ssh_dir).expect("can't create directory");
        let target = ssh_dir.join("id_rsa");
        std::fs::write(&target, "secret").expect("can't write");

        let link = dir.path().join("notes.txt");
        std::os::unix::fs::symlink(&target, &link).expect("can't create symlink");

        let err = read(&link, 0, 100).expect_err("should be denied");
        assert!(matches!(err, ToolError::PathDenied(_)));
    }

    /// `POLARIS_TUNE=find-path` names one `find` as the way to locate a
    /// path, instead of one read per parent level. Off keeps the old text.
    #[test]
    fn the_not_found_hint_names_one_find_only_when_the_switch_is_on() {
        let missing = || std::io::Error::from(std::io::ErrorKind::NotFound);
        let on = missing_path_error_with(missing(), true).to_string();
        assert!(on.contains("use one find command (bash)"), "{on}");
        assert!(
            !on.contains("read an existing parent directory to discover"),
            "{on}"
        );
        let off = missing_path_error_with(missing(), false).to_string();
        assert!(
            off.contains("read an existing parent directory to discover"),
            "{off}"
        );
        assert!(!off.contains("find command"), "{off}");
        // Only a not-found error gets the hint; anything else passes through.
        let other = missing_path_error_with(
            std::io::Error::from(std::io::ErrorKind::PermissionDenied),
            true,
        );
        assert!(!other.to_string().contains("find command"), "{other}");
    }

    #[test]
    fn missing_file_is_io_error_not_denied() {
        // A nonexistent file fails to normalize (canonicalize).
        // Misreporting that as a denial would make the model mistake a
        // typo for "can't read because it's a secret file".
        let dir = tempfile::tempdir().expect("can't create temp dir");
        let missing = dir.path().join("does-not-exist.txt");

        let err = read(&missing, 0, 100).expect_err("should be an error");
        assert!(matches!(err, ToolError::Io(_)));
        assert!(
            err.to_string()
                .contains("read an existing parent directory to discover available files")
        );
    }

    #[test]
    fn directories_are_listed_instead_of_being_rejected() {
        let dir = tempfile::tempdir().expect("can't create temp dir");
        std::fs::write(dir.path().join("entry.txt"), "x").unwrap();
        assert_eq!(
            read(dir.path(), 0, 100).unwrap(),
            "1\tfile\t\"entry.txt\"\n"
        );
    }

    #[test]
    #[cfg(unix)]
    fn refuses_device_files() {
        // The actual path that made the review's process consume 2.26 GB
        // of memory. Since this is rejected at the metadata stage, this
        // call returns an error immediately without reading any content at
        // all.
        let err = read(std::path::Path::new("/dev/zero"), 0, 100).expect_err("should be denied");
        assert!(matches!(err, ToolError::NotAFile(_)));
    }

    // Control characters in file names cannot exist on Windows (NTFS).
    #[cfg(unix)]
    #[test]
    fn directory_listing_is_sorted_kinded_and_escapes_names() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        std::fs::write(dir.path().join("zeta.txt"), "z").unwrap();
        std::fs::create_dir(dir.path().join("alpha")).unwrap();
        std::fs::write(dir.path().join("line\nbreak"), "control").unwrap();

        let out = read(dir.path(), 0, 100).expect("can't list directory");
        assert_eq!(
            out,
            "1\tdirectory\t\"alpha\"\n2\tfile\t\"line\\nbreak\"\n3\tfile\t\"zeta.txt\"\n"
        );
    }

    #[test]
    fn directory_listing_honors_pagination_and_empty_directory() {
        let empty = tempfile::tempdir().expect("can't create temp directory");
        assert_eq!(read(empty.path(), 0, 100).unwrap(), "(empty directory)");

        let dir = tempfile::tempdir().expect("can't create temp directory");
        for name in ["alpha", "beta", "gamma"] {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        assert_eq!(
            read(dir.path(), 1, 1).unwrap(),
            "2\tfile\t\"beta\"\n(showed entries 2-2 of 3 discovered. continue with offset=2.)\n"
        );
        assert_eq!(
            read(dir.path(), 3, 1).unwrap(),
            "(0 entries: offset 3 is past the 3 discovered entries)"
        );
        assert_eq!(read(dir.path(), 0, 0).unwrap(), "(0 entries: limit is 0)");
    }

    #[test]
    fn directory_listing_omits_lexically_denied_children() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        std::fs::write(dir.path().join("visible.txt"), "ordinary").unwrap();
        std::fs::write(dir.path().join(".env"), "DUMMY_SECRET_SENTINEL").unwrap();
        std::fs::write(dir.path().join("id_rsa"), "DUMMY_SECRET_SENTINEL").unwrap();

        assert_eq!(
            read(dir.path(), 0, 100).unwrap(),
            "1\tfile\t\"visible.txt\"\n"
        );
    }

    #[test]
    #[cfg(unix)]
    fn directory_listing_checks_children_against_the_canonical_parent() {
        let root = tempfile::tempdir().expect("can't create temp directory");
        let protected = root.path().join(".polaris");
        std::fs::create_dir(&protected).unwrap();
        std::fs::write(protected.join("auth.json"), "DUMMY_SECRET_SENTINEL").unwrap();
        std::fs::write(protected.join("config.toml"), "ordinary config").unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&protected, &alias).unwrap();

        assert_eq!(read(&alias, 0, 100).unwrap(), "1\tfile\t\"config.toml\"\n");
    }

    #[test]
    #[cfg(unix)]
    fn directory_listing_does_not_follow_child_symlinks() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        let target = tempfile::NamedTempFile::new().expect("can't create target");
        std::os::unix::fs::symlink(target.path(), dir.path().join("alias")).unwrap();

        assert_eq!(read(dir.path(), 0, 100).unwrap(), "1\tsymlink\t\"alias\"\n");
    }

    #[test]
    fn small_files_shows_what_fits_and_counts_the_rest() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        std::fs::write(dir.path().join("big.txt"), "x".repeat(100)).unwrap();
        std::fs::write(dir.path().join(".env"), "DUMMY_SECRET_SENTINEL").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub").join("inner.txt"), "inner").unwrap();

        let out = small_files(dir.path(), 50);
        assert!(out.contains("== a.txt ==\n1\talpha\n"), "{out}");
        assert!(out.contains("1 more files not shown"), "{out}");
        assert!(!out.contains("DUMMY_SECRET_SENTINEL"), "{out}");
        assert!(!out.contains("inner"), "{out}");
        assert_eq!(small_files(dir.path(), 0), "");
    }

    #[test]
    fn directory_listing_respects_the_output_byte_cap() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        for index in 0..100 {
            std::fs::write(dir.path().join(format!("entry-{index:03}-long-name")), "x").unwrap();
        }

        let out = read_with_budget(dir.path(), 0, usize::MAX, Some(1024)).unwrap();
        assert!(
            out.len() <= 1024,
            "directory output exceeded cap: {}",
            out.len()
        );
        assert!(
            out.contains("byte cap"),
            "missing byte cap continuation: {out}"
        );
    }

    // Control characters in file names cannot exist on Windows (NTFS).
    #[cfg(unix)]
    #[test]
    fn directory_listing_reports_a_name_that_cannot_fit_the_byte_cap() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        let name = "\u{1}".repeat(255);
        std::fs::write(dir.path().join(name), "x").unwrap();

        let err = read_with_budget(dir.path(), 0, 100, Some(1024)).unwrap_err();
        assert!(matches!(err, ToolError::Io(_)));
        assert!(
            err.to_string()
                .contains("increase POLARIS_READ_OUTPUT_BYTES")
        );
    }

    #[test]
    fn directory_listing_marks_the_scan_limit_incomplete() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        for index in 0..MAX_DIRECTORY_ENTRIES {
            std::fs::write(dir.path().join(format!("entry-{index:05}")), "x").unwrap();
        }

        let out = read(dir.path(), 0, usize::MAX).unwrap();
        assert!(out.contains("listing incomplete after scanning 10000 entries"));
    }

    #[test]
    fn a_huge_limit_is_still_bounded_by_the_output_byte_cap() {
        // A file well under MAX_READ_BYTES, but with enough lines that an
        // unbounded `limit` would render past MAX_READ_OUTPUT_BYTES. Before
        // this cap existed, nothing stopped this from coming back whole.
        let line = "x".repeat(200);
        let line_count = (MAX_READ_OUTPUT_BYTES / (line.len() + 10)) * 2;
        let lines: Vec<String> = (0..line_count).map(|_| line.clone()).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let f = fixture(&refs);

        let out = read(f.path(), 0, usize::MAX).expect("can't read");

        assert!(
            out.len() <= MAX_READ_OUTPUT_BYTES + line.len() + 256,
            "output exceeds the byte cap: {} bytes",
            out.len()
        );
        assert!(
            out.contains("continue with offset="),
            "missing wording indicating the output was truncated: {}",
            &out[out.len().saturating_sub(160)..]
        );
    }

    #[test]
    fn a_single_line_over_the_output_byte_cap_is_still_returned() {
        // Returning "truncated" without showing even one line leaves the
        // model with no next move at all. Always emit the first line.
        let huge_line = "x".repeat(MAX_READ_OUTPUT_BYTES + 10);
        let f = fixture(&[&huge_line]);

        let out = read(f.path(), 0, 100).expect("can't read");
        assert!(
            out.starts_with("1\t"),
            "the first line was not shown: {}",
            &out[..out.len().min(80)]
        );
        assert!(
            !out.contains("continue with offset="),
            "says it was truncated even though the only line was shown"
        );
    }

    #[test]
    fn experimental_budget_preserves_line_continuation_and_unicode() {
        let f = fixture(&[&"日本語".repeat(300), "last"]);
        let out = read_with_budget(f.path(), 0, 100, Some(1024)).unwrap();
        assert!(out.starts_with("1\t日本語"));
        assert!(out.contains("truncated within the line"));
        assert!(out.contains("continue with offset=1"));
        assert!(out.len() < 1400);
        assert_eq!(
            read_with_budget(f.path(), 1, 100, Some(1024)).unwrap(),
            "2\tlast\n"
        );
    }

    #[test]
    fn experimental_budget_leaves_small_reads_unchanged() {
        let f = fixture(&["alpha", "beta"]);
        assert_eq!(
            read_with_budget(f.path(), 0, 100, Some(1024)).unwrap(),
            read_with_budget(f.path(), 0, 100, None).unwrap()
        );
    }

    #[test]
    fn refuses_files_over_the_size_ceiling() {
        let dir = tempfile::tempdir().expect("can't create temp dir");
        let path = dir.path().join("huge.txt");
        let f = std::fs::File::create(&path).expect("can't create");
        f.set_len(MAX_READ_BYTES + 1).expect("can't set size");

        let err = read(&path, 0, 100).expect_err("should be denied");
        match err {
            ToolError::TooLarge {
                limit,
                actual,
                path: p,
            } => {
                assert_eq!(limit, MAX_READ_BYTES);
                assert_eq!(actual, MAX_READ_BYTES + 1);
                assert!(p.contains("huge.txt"));
            }
            other => panic!("expected TooLarge but got {other:?}"),
        }
    }

    #[test]
    fn files_at_the_size_ceiling_are_still_allowed() {
        let dir = tempfile::tempdir().expect("can't create temp dir");
        let path = dir.path().join("at_limit.txt");
        std::fs::write(&path, "just one line\n").expect("can't write");

        let out = read(&path, 0, 100).expect("should be readable since it's under the cap");
        assert_eq!(out, "1\tjust one line\n");
    }

    #[test]
    fn empty_file_says_so_instead_of_looking_like_a_match() {
        let f = tempfile::NamedTempFile::new().expect("can't create temp file");
        let out = read(f.path(), 0, 100).expect("should be readable");
        assert_eq!(out, "(empty file)");
    }

    #[test]
    fn limit_zero_says_so_instead_of_looking_empty() {
        let f = fixture(&["a", "b", "c"]);
        let out = read(f.path(), 0, 0).expect("should be readable");
        assert_eq!(out, "(0 lines: limit is 0)");
    }

    #[test]
    fn offset_past_end_of_file_says_so_instead_of_looking_empty() {
        let f = fixture(&(0..10).map(|_| "line").collect::<Vec<_>>());
        let out = read(f.path(), 5000, 100).expect("should be readable");
        assert_eq!(out, "(0 lines: offset 5000 is past the total 10 lines)");
    }

    #[test]
    fn offset_exactly_at_line_count_is_also_past_end() {
        // offset is 0-based. An offset exactly equal to the line count is
        // "just past the last line"; getting the boundary off by one
        // either drops the last line or lets one extra out-of-range line
        // through.
        let f = fixture(&["a", "b", "c"]);
        let out = read(f.path(), 3, 100).expect("should be readable");
        assert_eq!(out, "(0 lines: offset 3 is past the total 3 lines)");
    }

    #[cfg(windows)]
    #[test]
    fn windows_alias_spellings_are_denied_before_opening() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        let file = dir.path().join("plain.txt");
        std::fs::write(&file, "visible\n").unwrap();
        assert_eq!(read(&file, 0, 10).unwrap(), "1\tvisible\n");
        let base = dir.path().display().to_string();
        for spelled in [
            format!(r"{base}\plain.txt."),
            format!(r"{base}\plain.txt "),
            format!(r"{base}\plain.txt:stream"),
            format!(r"{base}\CON"),
            format!(r"{base}\nul.txt"),
            format!(r"\\?\{base}\plain.txt"),
            r"\\localhost\c$\Windows\win.ini".to_string(),
        ] {
            let err = read(Path::new(&spelled), 0, 10).unwrap_err();
            assert!(
                matches!(err, ToolError::PathDenied(_)),
                "{spelled}: {err:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_opened_handle_is_rejudged_by_its_final_name() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        let secret = dir.path().join(".aws").join("config");
        std::fs::create_dir(secret.parent().unwrap()).unwrap();
        std::fs::write(&secret, "[default]\n").unwrap();
        // Called directly, past the spelling checks: only the final name
        // of the opened handle can deny this.
        let err = super::windows_admission::read_opened(&secret, MAX_READ_BYTES).unwrap_err();
        assert!(matches!(err, ToolError::PathDenied(_)), "{err:?}");
        let plain = dir.path().join("plain.txt");
        std::fs::write(&plain, "ok\n").unwrap();
        assert_eq!(
            super::windows_admission::read_opened(&plain, MAX_READ_BYTES).unwrap(),
            "ok\n"
        );
    }

    // Request economy M3: `mode=outline` goes through the same admission as
    // a full read and only renders the result differently.

    #[test]
    fn outline_shows_the_structure_and_not_the_body() {
        let dir = tempfile::tempdir().expect("can't create temp dir");
        let path = dir.path().join("store.py");
        std::fs::write(
            &path,
            "class Store:\n    def get(self):\n        return SECRET_BODY\n",
        )
        .unwrap();
        let out = outline(&path).unwrap();
        assert!(out.starts_with(crate::outline::HEADER), "{out}");
        assert!(
            out.contains("1\tclass Store:\n2\t    def get(self):\n"),
            "{out}"
        );
        assert!(!out.contains("SECRET_BODY"), "{out}");
    }

    #[test]
    fn outline_refuses_what_a_full_read_refuses() {
        let denied = Path::new("/home/u/.ssh/id_rsa");
        assert!(matches!(outline(denied), Err(ToolError::PathDenied(_))));
        let dir = tempfile::tempdir().expect("can't create temp dir");
        let blob = dir.path().join("blob.py");
        std::fs::write(&blob, [0xff_u8, 0xfe, 0x00, 0x80]).unwrap();
        assert!(read(&blob, 0, 10).is_err());
        assert!(
            outline(&blob).is_err(),
            "a binary file must fail as it does for full"
        );
    }

    #[test]
    #[cfg(unix)]
    fn outline_refuses_a_symlink_to_a_denied_target() {
        let dir = tempfile::tempdir().expect("can't create temp dir");
        let ssh_dir = dir.path().join(".ssh");
        std::fs::create_dir(&ssh_dir).unwrap();
        let target = ssh_dir.join("id_rsa.py");
        std::fs::write(&target, "def leaked():\n    pass\n").unwrap();
        let link = dir.path().join("notes.py");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(matches!(outline(&link), Err(ToolError::PathDenied(_))));
    }

    #[test]
    fn outline_of_a_file_over_the_ceiling_reports_its_size_without_reading() {
        let dir = tempfile::tempdir().expect("can't create temp dir");
        let path = dir.path().join("huge.py");
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(MAX_READ_BYTES + 1).unwrap();
        let out = outline(&path).unwrap();
        assert!(out.starts_with(crate::outline::HEADER), "{out}");
        let size = format!(
            "({} bytes, over the {MAX_READ_BYTES} byte read limit",
            MAX_READ_BYTES + 1
        );
        assert!(out.contains(&size), "{out}");
    }

    #[test]
    fn outline_of_a_directory_is_the_ordinary_listing() {
        let dir = tempfile::tempdir().expect("can't create temp dir");
        std::fs::write(dir.path().join("plain.txt"), "x\n").unwrap();
        let listed = outline(dir.path()).unwrap();
        assert!(listed.contains("plain.txt"), "{listed}");
        assert_eq!(listed, read(dir.path(), 0, DEFAULT_LIMIT).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn outline_denies_windows_alias_spellings() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        let file = dir.path().join("plain.py");
        std::fs::write(&file, "def f():\n    pass\n").unwrap();
        assert!(outline(&file).unwrap().contains("1\tdef f():"));
        let base = dir.path().display().to_string();
        for spelled in [
            format!(r"{base}\plain.py."),
            format!(r"{base}\plain.py:stream"),
            format!(r"{base}\CON"),
            format!(r"\\?\{base}\plain.py"),
        ] {
            let err = outline(Path::new(&spelled)).unwrap_err();
            assert!(
                matches!(err, ToolError::PathDenied(_)),
                "{spelled}: {err:?}"
            );
        }
    }

    /// `child-read-cap` (P12), both branches: off, a read returns everything
    /// it is allowed; on, a child's read stops at 64 KB and says where to
    /// continue. The switch is a bool, so no environment is set here.
    #[test]
    fn the_child_read_cap_holds_output_to_64_kb_with_an_offset_hint() {
        let dir = tempfile::tempdir().expect("can't create temp directory");
        let file = dir.path().join("long.txt");
        let body: String = (1..=20_000).map(|i| format!("line {i:05}\n")).collect();
        std::fs::write(&file, &body).unwrap();

        let off = read_with_child_cap(&file, 0, 100_000, false).unwrap();
        assert!(off.len() > CHILD_OUTPUT_BYTES, "{}", off.len());
        assert!(!off.contains("continue with offset="));

        let on = read_with_child_cap(&file, 0, 100_000, true).unwrap();
        assert!(on.len() <= CHILD_OUTPUT_BYTES + 256, "{}", on.len());
        assert!(on.starts_with("1\tline 00001\n"), "{on}");
        assert!(on.contains("continue with offset="), "{on}");
        assert_eq!(read(&file, 0, 100_000).unwrap(), off);
    }
}
