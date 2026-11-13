//! OS-sourced Windows profile paths. This does not enable authentication stores.
use super::{WindowsPinnedDirectory, validate_windows_component};
use std::{
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Storage::FileSystem::GetLongPathNameW,
    System::Com::CoTaskMemFree,
    UI::Shell::{FOLDERID_Profile, SHGetKnownFolderPath},
};

const MAX_WCHARS: usize = 32_768;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WindowsHomeError {
    #[error("OS user home lookup failed")]
    Lookup,
    #[error("OS user home lookup exceeds limit")]
    Limit,
    #[error("OS user home path is invalid")]
    InvalidPath,
    #[error("OS user home directory is unavailable")]
    Unavailable,
}

/// Lexical input check only. Verbatim paths are internal canonical results,
/// never accepted here as user-selected drive paths. Existing directories must
/// also be opened without following reparse points before authorizing I/O.
pub fn validate_absolute_path(path: &Path) -> Result<(), WindowsHomeError> {
    let text = path
        .as_os_str()
        .to_str()
        .ok_or(WindowsHomeError::InvalidPath)?;
    let bytes = text.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || bytes[2] != b'\\'
        || text.contains('/')
    {
        return Err(WindowsHomeError::InvalidPath);
    }
    if path.as_os_str().encode_wide().count() >= MAX_WCHARS {
        return Err(WindowsHomeError::Limit);
    }
    let suffix = &text[3..];
    if suffix.is_empty() {
        return Ok(());
    }
    let suffix = suffix.strip_suffix('\\').unwrap_or(suffix);
    for name in suffix.split('\\') {
        validate_windows_component(std::ffi::OsStr::new(name))
            .map_err(|_| WindowsHomeError::InvalidPath)?;
    }
    Ok(())
}

struct ProfileAllocation(windows_sys::core::PWSTR);
impl Drop for ProfileAllocation {
    fn drop(&mut self) {
        // SHGetKnownFolderPath requires freeing even a failed call's result;
        // CoTaskMemFree also accepts null.
        unsafe { CoTaskMemFree(self.0.cast()) };
    }
}

fn profile_path() -> Result<PathBuf, WindowsHomeError> {
    let mut pointer = null_mut();
    // No creation flag and no supplied token: resolve only the current OS user.
    let status = unsafe { SHGetKnownFolderPath(&FOLDERID_Profile, 0, null_mut(), &mut pointer) };
    let allocation = ProfileAllocation(pointer);
    if status != 0 || allocation.0.is_null() {
        return Err(WindowsHomeError::Lookup);
    }
    let mut length = 0;
    // SAFETY: a successful OS call supplies a NUL-terminated UTF-16 allocation.
    while length < MAX_WCHARS && unsafe { *allocation.0.add(length) } != 0 {
        length += 1;
    }
    if length == MAX_WCHARS {
        return Err(WindowsHomeError::Limit);
    }
    let value = unsafe { std::slice::from_raw_parts(allocation.0, length) };
    Ok(PathBuf::from(OsString::from_wide(value)))
}

fn long_path(path: &Path) -> Result<PathBuf, WindowsHomeError> {
    // Input was checked as a plain drive path. The internal prefix removes the
    // legacy MAX_PATH limit without changing machine-wide long-path settings.
    let mut extended = OsString::from(r"\\?\");
    extended.push(path);
    let input: Vec<u16> = extended.encode_wide().chain(Some(0)).collect();
    let mut capacity = 512;
    for _ in 0..3 {
        let mut buffer = vec![0; capacity];
        let length =
            unsafe { GetLongPathNameW(input.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) }
                as usize;
        if length == 0 {
            return Err(WindowsHomeError::Unavailable);
        }
        if length < capacity {
            return Ok(PathBuf::from(OsString::from_wide(&buffer[..length])));
        }
        if length > MAX_WCHARS {
            return Err(WindowsHomeError::Limit);
        }
        capacity = length;
    }
    Err(WindowsHomeError::Limit)
}

fn trusted_home_with(
    lookup: impl FnOnce() -> Result<PathBuf, WindowsHomeError>,
) -> Result<PathBuf, WindowsHomeError> {
    let original = lookup()?;
    validate_absolute_path(&original)?;
    if original.parent().is_none() {
        return Err(WindowsHomeError::InvalidPath);
    }
    let pin = WindowsPinnedDirectory::open_existing(&original)
        .map_err(|_| WindowsHomeError::Unavailable)?;
    let canonical = long_path(&original)?
        .canonicalize()
        .map_err(|_| WindowsHomeError::Unavailable)?;
    let current = WindowsPinnedDirectory::open_existing(&canonical)
        .map_err(|_| WindowsHomeError::Unavailable)?;
    if pin.identity() != current.identity() {
        return Err(WindowsHomeError::Unavailable);
    }
    pin.revalidate()
        .map_err(|_| WindowsHomeError::Unavailable)?;
    current
        .revalidate()
        .map_err(|_| WindowsHomeError::Unavailable)?;
    Ok(canonical)
}

/// A checked path, not a retained capability. Consumers must pin their own
/// directories again. No environment fallback or authentication I/O occurs.
pub fn trusted_user_home() -> Result<PathBuf, WindowsHomeError> {
    trusted_home_with(profile_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let mut builder = tempfile::Builder::new();
        builder.prefix("m1-home-");
        match std::env::var_os("POLARIS_WINDOWS_TEST_ROOT") {
            Some(root) => builder.tempdir_in(root),
            None => builder.tempdir(),
        }
        .unwrap()
    }

    fn plain(path: &Path) -> PathBuf {
        let text = path.to_str().unwrap();
        PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text))
    }

    #[test]
    fn windows_m1_home_accepts_pinned_unicode_directory_and_returns_canonical_path() {
        let fixture = fixture();
        let home = fixture.path().join("home 日本語");
        std::fs::create_dir(&home).unwrap();
        assert_eq!(
            trusted_home_with(|| Ok(plain(&home))).unwrap(),
            home.canonicalize().unwrap()
        );
    }

    #[test]
    fn windows_m1_home_rejects_file_and_failed_lookup() {
        let fixture = fixture();
        let file = fixture.path().join("file");
        std::fs::write(&file, b"unchanged").unwrap();
        assert_eq!(
            trusted_home_with(|| Ok(plain(&file))),
            Err(WindowsHomeError::Unavailable)
        );
        assert_eq!(
            trusted_home_with(|| Err(WindowsHomeError::Lookup)),
            Err(WindowsHomeError::Lookup)
        );
        assert_eq!(std::fs::read(file).unwrap(), b"unchanged");
    }

    #[test]
    fn windows_m1_paths_reject_namespaces_traversal_and_device_names() {
        for path in [r"C:\Users\name", r"D:\with space\日本語", r"C:\"] {
            assert!(validate_absolute_path(Path::new(path)).is_ok(), "{path}");
        }
        for path in [
            "",
            "relative",
            r"C:relative",
            r"\rooted",
            r"\\server\share",
            r"\\?\C:\Users\name",
            r"\\?\GLOBALROOT\Device",
            r"\\.\C:\Users",
            r"C:/Users/name",
            r"C:\Users\\name",
            r"C:\Users\..\name",
            r"C:\Users\.\name",
            r"C:\Users\name.",
            r"C:\Users\name ",
            r"C:\Users\name:stream",
            r"C:\Users\CONIN$",
        ] {
            assert!(validate_absolute_path(Path::new(path)).is_err(), "{path:?}");
        }
    }

    #[test]
    fn windows_m1_home_rejects_junction_before_canonicalization() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::{
            System::SystemInformation::GetSystemDirectoryW, System::Threading::CREATE_NO_WINDOW,
        };
        let fixture = fixture();
        let target = fixture.path().join("target");
        let alias = fixture.path().join("junction");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("sentinel"), b"unchanged").unwrap();
        let mut system = [0; 260];
        let length =
            unsafe { GetSystemDirectoryW(system.as_mut_ptr(), system.len() as u32) } as usize;
        assert!(length > 0 && length < system.len());
        let cmd = PathBuf::from(OsString::from_wide(&system[..length])).join("cmd.exe");
        let output = std::process::Command::new(cmd)
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&target)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .unwrap();
        assert!(output.status.success(), "junction fixture failed");
        let result = trusted_home_with(|| Ok(plain(&alias)));
        std::fs::remove_dir(&alias).unwrap();
        assert_eq!(result, Err(WindowsHomeError::Unavailable));
        assert_eq!(
            std::fs::read(target.join("sentinel")).unwrap(),
            b"unchanged"
        );
    }

    #[test]
    fn windows_m1_os_home_ignores_home_environment_in_an_isolated_process() {
        const CHILD: &str = "POLARIS_M1_HOME_PROBE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let home = trusted_user_home().unwrap();
            assert!(home.is_absolute());
            assert!(home.is_dir());
            for name in ["HOME", "USERPROFILE"] {
                assert_ne!(Some(home.as_os_str()), std::env::var_os(name).as_deref());
            }
            return;
        }
        let fixture = fixture();
        let fake = fixture.path().join("forged-home");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "protection::windows_home::tests::windows_m1_os_home_ignores_home_environment_in_an_isolated_process", "--test-threads=1"])
            .env(CHILD, "1").env("HOME", &fake).env("USERPROFILE", &fake).output().unwrap();
        assert!(
            output.status.success(),
            "OS profile probe failed: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
