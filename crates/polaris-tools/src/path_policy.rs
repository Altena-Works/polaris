//! Decides which paths reading is denied on. Leans toward avoiding missed
//! secrets rather than avoiding over-broad denials.
//!
//! All comparisons are done after lowercasing. macOS's default filesystem is
//! case-insensitive, so a spelling like `.SSH` or `.ENV` still reaches the
//! same underlying secret. Until the sandbox is in place, this function is
//! the only line of defense, so no drift toward under-denial is tolerated.
//!
//! There used to be a separate, independent function,
//! `polaris_core::secret_screen::is_excluded_path`, responsible for the path
//! exclusion judgment made before writing to the audit log (`polaris-tools`
//! cannot depend on `polaris-core`, so it could never be called directly
//! anyway). Having two public functions with a similar purpose sitting side
//! by side, with only one of them actually wired in, was itself the
//! dangerous part — whoever touched this next would use whichever one they
//! found, with a coin-flip's chance of picking the one that protected
//! nothing. Task 12 cross-checked the two, folded in the coverage that only
//! `is_excluded_path` had (bare-extension files, e.g. a name that is just
//! `.pem` with nothing else, which doesn't count as an extension), and then
//! deleted `is_excluded_path`. When this list grows in the future, fold the
//! change in here rather than creating a second implementation to maintain
//! in parallel.

use std::path::Path;

/// Deny if any of these directory names appear as a path component
/// (compared lowercase).
const DENIED_DIRS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    "gcloud",
    "keychains",
    ".docker",
    ".kube",
];

/// Deny if the file name exactly matches one of these (compared lowercase).
const DENIED_NAMES: &[&str] = &[
    ".env",
    "credentials",
    "id_rsa",
    "id_dsa",
    "id_ed25519",
    "id_ecdsa",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".envrc",
    ".git-credentials",
    ".pgpass",
    ".my.cnf",
    "credentials.json",
    "service-account.json",
];

/// Deny if the extension is one of these (compared lowercase).
const DENIED_EXTS: &[&str] = &["pem", "key", "p12", "pfx", "pub", "p8", "jks", "keystore"];

pub fn is_denied(path: &Path) -> bool {
    // Windows opens `name:stream`, `name.` and `name ` as `name`; judge the
    // name Windows actually opens.
    #[cfg(windows)]
    let normalized = windows::normalized(path);
    #[cfg(windows)]
    let path = normalized.as_path();
    #[cfg(windows)]
    if windows::is_denied(path) {
        return true;
    }
    for c in path.components() {
        let s = c.as_os_str().to_string_lossy().to_lowercase();
        if DENIED_DIRS.iter().any(|d| s == *d) {
            return true;
        }
    }

    if is_proc_environ(path) || is_gh_hosts_file(path) || is_harness_credential(path) {
        return true;
    }

    let Some(name) = path.file_name().map(|n| n.to_string_lossy().to_lowercase()) else {
        return false;
    };

    if DENIED_NAMES.iter().any(|n| name == *n) {
        return true;
    }
    // Also deny suffixed forms like `.env.local`. Doesn't sweep in
    // `environment.rs`.
    if name.starts_with(".env.") {
        return true;
    }
    // Deny only macOS keychain files. Don't sweep in an ordinary source
    // file that merely contains the word "keychain", like
    // `keychain_helpers.rs`, via a partial match.
    if name.ends_with(".keychain") || name.ends_with(".keychain-db") {
        return true;
    }
    // Judge by a suffix match on the file name itself, not
    // `Path::extension()`. `Path::extension()` treats a name that starts
    // with `.` and contains no other `.` (a bare `.pem`, for example) as a
    // hidden file and returns no extension, which misses a bare-extension
    // file that is itself key material
    // (`Path::new(".pem").extension()` returns `None` for `/tmp/x/.pem` —
    // a gap discovered in Task 12 by cross-checking against
    // `secret_screen::is_excluded_path`, which didn't have this hole
    // because it used a plain string suffix match. Folded in here).
    if DENIED_EXTS.iter().any(|e| name.ends_with(&format!(".{e}"))) {
        return true;
    }
    false
}

/// Windows-only rows (spec 4-5). Unix spellings with `:` or trailing dots are
/// real, distinct names there, so none of this applies outside Windows.
#[cfg(windows)]
mod windows {
    use std::path::{Component, Path, PathBuf};

    /// Drop an alternate data stream suffix and trailing dots and spaces from
    /// every normal component, as Win32 path normalization does.
    pub(super) fn normalized(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for component in path.components() {
            match component {
                Component::Normal(name) => {
                    let name = name.to_string_lossy();
                    let name = name.split(':').next().unwrap_or_default();
                    let name = name.trim_end_matches(['.', ' ']);
                    out.push(if name.is_empty() { "." } else { name });
                }
                other => out.push(other.as_os_str()),
            }
        }
        out
    }

    fn lowered(path: &Path) -> Vec<String> {
        path.components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_string_lossy().to_lowercase()),
                _ => None,
            })
            .collect()
    }

    fn contains(components: &[String], run: &[&str]) -> bool {
        components
            .windows(run.len())
            .any(|window| window.iter().zip(run).all(|(a, b)| a == b))
    }

    pub(super) fn is_denied(path: &Path) -> bool {
        let components = lowered(path);
        if components.iter().any(|name| name == ".azure") {
            return true;
        }
        // DPAPI credential blobs and master keys.
        if contains(
            &components,
            &["appdata", "roaming", "microsoft", "credentials"],
        ) || contains(
            &components,
            &["appdata", "local", "microsoft", "credentials"],
        ) || contains(&components, &["appdata", "roaming", "microsoft", "protect"])
        {
            return true;
        }
        let Some(name) = components.last() else {
            return false;
        };
        // Chromium browsers (Chrome, Edge, Brave) keep profiles under
        // AppData\Local\...\User Data; Firefox under Roaming\Mozilla.
        if contains(&components, &["appdata", "local"])
            && components.iter().any(|part| part == "user data")
            && matches!(name.as_str(), "login data" | "cookies")
        {
            return true;
        }
        contains(
            &components,
            &["appdata", "roaming", "mozilla", "firefox", "profiles"],
        ) && matches!(name.as_str(), "logins.json" | "cookies.sqlite" | "key4.db")
    }
}

/// OAuth/API stores, their atomic-write temporary files and MCP detector sources
/// are credentials; ordinary source-tree auth.json and Polaris configuration remain readable.
fn is_harness_credential(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase());
    let Some(name) = name else { return false };
    let directory = path
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().to_lowercase());
    let grandparent = path
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().to_lowercase());
    if directory.as_deref() == Some("mcp") && grandparent.as_deref() == Some(".polaris") {
        let store = name.strip_suffix(".tmp").unwrap_or(&name);
        return matches!(
            store,
            "servers.json" | "secrets.json" | "catalog.json" | "owner.lock"
        );
    }
    match directory.as_deref() {
        Some(".polaris") => matches!(
            name.as_str(),
            "auth.json"
                | "auth.json.tmp"
                | "api_key.json"
                | "api_key.json.tmp"
                | "decision_keys.json"
                | "decision_keys.json.tmp"
        ),
        Some(".codex") => matches!(name.as_str(), "auth.json" | "auth.json.tmp" | "config.toml"),
        // MCP detector sources may hold header and environment credentials.
        _ => name == ".claude.json",
    }
}

/// `/proc/<pid>/environ` (Linux) contains a process's environment variables
/// verbatim, including the harness's own `POLARIS_API_KEY`. However, `proc`
/// is also a directory name that can ordinarily show up in a source tree,
/// so this doesn't deny on the directory name alone; it combines that with
/// the file name being exactly `environ`.
fn is_proc_environ(path: &Path) -> bool {
    let is_environ = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase() == "environ")
        .unwrap_or(false);
    if !is_environ {
        return false;
    }
    path.components()
        .any(|c| c.as_os_str().to_string_lossy().to_lowercase() == "proc")
}

/// The GitHub CLI's `hosts.yml` contains a saved token in plain text. The
/// name `hosts.yml` alone is also used for other purposes (an Ansible
/// inventory, for example), so this denies only in combination with a `gh`
/// directory component.
fn is_gh_hosts_file(path: &Path) -> bool {
    let is_hosts_yml = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase() == "hosts.yml")
        .unwrap_or(false);
    if !is_hosts_yml {
        return false;
    }
    path.components()
        .any(|c| c.as_os_str().to_string_lossy().to_lowercase() == "gh")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn denies_harness_credentials_and_atomic_temporary_files() {
        for path in [
            "/home/u/.polaris/auth.json",
            "/home/u/.polaris/auth.json.tmp",
            "/home/u/.polaris/api_key.json",
            "/home/u/.polaris/api_key.json.tmp",
            "/home/u/.polaris/decision_keys.json",
            "/home/u/.polaris/decision_keys.json.tmp",
            "/home/u/.POLARIS/AUTH.JSON",
            "/home/u/.codex/auth.json",
            "/home/u/.codex/config.toml",
            "/home/u/.claude.json",
            "/home/u/.polaris/mcp/secrets.json",
            "/home/u/.polaris/mcp/secrets.json.tmp",
            "/home/u/.polaris/mcp/servers.json",
            "/home/u/.polaris/mcp/catalog.json",
        ] {
            assert!(is_denied(Path::new(path)), "{path}");
        }
        assert!(!is_denied(Path::new("/project/src/auth.json")));
        assert!(!is_denied(Path::new("/home/u/.polaris/config.toml")));
        assert!(!is_denied(Path::new("/home/u/.polaris/decision_keys.md")));
        assert!(!is_denied(Path::new("/project/mcp/servers.json")));
    }

    #[test]
    fn denies_secret_bearing_paths() {
        for p in [
            "/home/u/proj/.env",
            "/home/u/proj/.env.local",
            "/home/u/.ssh/id_ed25519",
            "/home/u/.ssh/known_hosts",
            "/home/u/.gnupg/secring.gpg",
            "/home/u/.aws/credentials",
            "/home/u/key.pem",
            "/home/u/cert.pub",
            "/home/u/Library/Keychains/login.keychain-db",
        ] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    #[test]
    fn allows_ordinary_source_paths() {
        for p in [
            "/home/u/proj/src/main.rs",
            "/home/u/proj/Cargo.toml",
            "/home/u/proj/docs/env-setup.md",
            "/home/u/proj/environment.rs",
        ] {
            assert!(!is_denied(Path::new(p)), "{p} should be allowed");
        }
    }

    #[test]
    fn allows_benign_keychain_named_source() {
        // Don't sweep in an ordinary source file that merely contains
        // "keychain" via a partial match.
        assert!(!is_denied(Path::new(
            "/home/u/proj/crates/polaris-tools/src/keychain_helpers.rs"
        )));
    }

    #[test]
    fn denies_case_variants_on_case_insensitive_filesystems() {
        // macOS's default filesystem is case-insensitive. `known_hosts`
        // doesn't hit any exact-match rule, so this only passes if the
        // directory component's case-folding is actually in effect (with
        // `.SSH/id_rsa`, the exact-match rule for `id_rsa` alone would
        // already pass it, so it couldn't verify the directory-side
        // folding).
        for p in [
            "/home/u/.SSH/known_hosts",
            "/home/u/proj/.ENV",
            "/home/u/key.PEM",
        ] {
            assert!(
                is_denied(Path::new(p)),
                "{p} should be denied regardless of case"
            );
        }
    }

    #[test]
    fn denies_gcloud_and_aws_directories_in_isolation() {
        // Confirm this can deny on the directory name alone, without
        // relying on the file-name-side rule (`credentials`, etc.). Neither
        // file name here matches DENIED_NAMES.
        for p in [
            "/home/u/.config/gcloud/credentials.db",
            "/home/u/.aws/config",
        ] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    // --- Important 4: coverage at least equal to secret_screen::is_excluded_path -------
    // Of the 9 paths the review measured as `is_denied == false`, verify 8
    // of them (excluding `/proc/self/environ`; `.zsh_history` is out of
    // scope because it's on neither list) one rule at a time.

    #[test]
    fn denies_netrc_npmrc_and_pypirc_by_exact_name() {
        for p in ["/home/u/.netrc", "/home/u/.npmrc", "/home/u/.pypirc"] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    #[test]
    fn denies_envrc_and_git_credentials_by_exact_name() {
        for p in ["/home/u/.envrc", "/home/u/proj/.git-credentials"] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    #[test]
    fn denies_pgpass_and_my_cnf_by_exact_name() {
        for p in ["/home/u/.pgpass", "/home/u/.my.cnf"] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    #[test]
    fn denies_cloud_credential_json_files_by_exact_name() {
        for p in [
            "/home/u/creds/credentials.json",
            "/home/u/gcp/service-account.json",
        ] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    #[test]
    fn denies_docker_and_kube_directories_in_isolation() {
        // Confirm this can deny on the directory name alone, without
        // relying on the file-name-side rule. `config.json` / `config`
        // match neither entry in DENIED_NAMES.
        for p in ["/home/u/.docker/config.json", "/home/u/.kube/config"] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    #[test]
    fn denies_gh_hosts_file_under_gh_directory() {
        assert!(is_denied(Path::new("/home/u/.config/gh/hosts.yml")));
    }

    #[test]
    fn denies_proc_self_environ() {
        assert!(is_denied(Path::new("/proc/self/environ")));
        // Also deny for another process's pid.
        assert!(is_denied(Path::new("/proc/1234/environ")));
    }

    #[test]
    fn denies_additional_key_extensions() {
        for p in ["/home/u/key.p8", "/home/u/app.jks", "/home/u/app.keystore"] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    #[test]
    fn denies_bare_dotfiles_named_after_a_sensitive_extension() {
        // `Path::extension()` treats a name that starts with `.` and
        // contains no other `.` (a bare-extension file like `.pem`) as a
        // hidden file and returns no extension. While `is_denied` relied on
        // this, it missed bare `.pem` / `.key` files that are themselves
        // key material (a gap Task 12 found by cross-checking against
        // `secret_screen::is_excluded_path`, and folded in here).
        assert_eq!(
            Path::new(".pem").extension(),
            None,
            "premise: extension() returns None"
        );
        for p in [
            "/home/u/.pem",
            "/home/u/.key",
            "/home/u/.pfx",
            "/home/u/.p12",
        ] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
    }

    #[test]
    fn denies_id_dsa_by_exact_name() {
        // Confirm this can deny on the file-name-only rule even outside a
        // `.ssh` directory (without relying on the directory-side rule).
        assert!(is_denied(Path::new("/home/u/backup/id_dsa")));
    }

    #[test]
    fn allows_benign_files_resembling_the_new_rules() {
        // Confirm the new rules are judged only by exact match, prefix,
        // suffix, or directory component, and don't degrade into a partial
        // match.
        for p in [
            // ".netrc" etc. are exact file-name matches; don't sweep in an
            // ordinary file that merely contains that string.
            "/home/u/docs/netrc-setup.md",
            "/home/u/src/npmrc_loader.rs",
            // ".docker" / ".kube" are exact directory-component matches;
            // don't sweep in a confusingly-named different directory.
            "/home/u/proj/docker-compose/README.md",
            "/home/u/proj/src/kubeconfig_loader.rs",
            // "hosts.yml" is denied only under a `gh` directory.
            "/home/u/proj/ansible/hosts.yml",
            // "environ" is denied only under a `proc` directory.
            "/home/u/proj/environ.rs",
            "/home/u/proj/proc/build.rs",
            // The extension rule matches a dot-separated extension; it
            // doesn't deny just because the string appears somewhere in
            // the middle of a file name.
            "/home/u/proj/src/jks_parser.rs",
            "/home/u/proj/notes/keystore-migration.md",
        ] {
            assert!(!is_denied(Path::new(p)), "{p} should be allowed");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_aliases_reach_the_name_windows_opens() {
        for p in [
            r"C:\Users\u\.ssh.\id_rsa",
            r"C:\Users\u\.ssh\id_rsa:$DATA",
            r"C:\Users\u\proj\.env::$DATA",
            r"C:\Users\u\proj\.env.",
            r"C:\Users\u\proj\.env ",
            r"C:\Users\u\proj\server.pem. . ",
            r"C:\Users\u\.polaris\auth.json:stream",
        ] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
        for p in [
            r"C:\Users\u\proj\src\main.rs",
            r"C:\Users\u\proj\notes.v1.md",
            r"C:\Users\u\proj\envoy\config.yaml",
        ] {
            assert!(!is_denied(Path::new(p)), "{p} should be allowed");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_credential_and_browser_stores_are_denied() {
        for p in [
            r"C:\Users\u\AppData\Roaming\Microsoft\Credentials\DFBE70A7E5CC19A3",
            r"C:\Users\u\AppData\Local\Microsoft\Credentials\0A1B",
            r"C:\Users\u\AppData\Roaming\Microsoft\Protect\S-1-5-21-1\key",
            r"C:\Users\u\AppData\Local\Google\Chrome\User Data\Default\Login Data",
            r"C:\Users\u\AppData\Local\Google\Chrome\User Data\Default\Network\Cookies",
            r"C:\Users\u\AppData\Local\Microsoft\Edge\User Data\Profile 1\Login Data",
            r"C:\Users\u\AppData\Local\BraveSoftware\Brave-Browser\User Data\Default\Cookies",
            r"C:\Users\u\AppData\Roaming\Mozilla\Firefox\Profiles\x.default\logins.json",
            r"C:\Users\u\AppData\Roaming\Mozilla\Firefox\Profiles\x.default\cookies.sqlite",
            r"C:\Users\u\AppData\Roaming\Mozilla\Firefox\Profiles\x.default\key4.db",
            r"C:\Users\u\.azure\msal_token_cache.json",
            r"c:\users\u\appdata\local\google\chrome\user data\default\login data",
        ] {
            assert!(is_denied(Path::new(p)), "{p} should be denied");
        }
        for p in [
            // Same names outside the browser profile stores.
            r"C:\Users\u\proj\docs\Login Data",
            r"C:\Users\u\proj\src\cookies.rs",
            r"C:\Users\u\proj\Cookies",
            r"C:\Users\u\AppData\Local\Google\Chrome\User Data\Default\Preferences",
            r"C:\Users\u\proj\azure\deploy.bicep",
            r"C:\Users\u\proj\Protect\notes.md",
        ] {
            assert!(!is_denied(Path::new(p)), "{p} should be allowed");
        }
    }
}

#[cfg(any(unix, windows))]
pub mod tree_admission;
