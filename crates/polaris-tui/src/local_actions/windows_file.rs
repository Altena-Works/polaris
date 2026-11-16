//! Host-owned new-file saves bound to a retained, non-reparse parent.
use polaris_auth::protection::{
    ProtectedPathsSnapshot, WindowsFileIdentity, WindowsPinnedDirectory,
    validate_windows_absolute_path,
};
use std::{
    fs::File,
    io::{Read, Seek, Write},
    mem::zeroed,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE},
    Globalization::{CSTR_EQUAL, CompareStringOrdinal},
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle, GetFinalPathNameByHandleW,
        OPEN_EXISTING, VOLUME_NAME_DOS, VOLUME_NAME_GUID,
    },
};

const MAX_CONTENT: usize = 16 * 1024 * 1024;
fn error() -> String {
    std::io::Error::last_os_error().to_string()
}
fn plain_path(path: &Path) -> Result<PathBuf, String> {
    let text = path.to_str().ok_or("Invalid destination path")?;
    let path = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text));
    validate_windows_absolute_path(&path)
        .map_err(|_| "The destination must be an unaliased absolute drive path".to_owned())?;
    Ok(path)
}
fn same(left: &[u16], right: &[u16]) -> bool {
    let (Ok(a), Ok(b)) = (i32::try_from(left.len()), i32::try_from(right.len())) else {
        return false;
    };
    !left.is_empty()
        && !right.is_empty()
        && unsafe { CompareStringOrdinal(left.as_ptr(), a, right.as_ptr(), b, 1) } == CSTR_EQUAL
}
fn final_path(handle: HANDLE, volume: u32) -> Result<Vec<u16>, String> {
    let mut name = vec![0u16; 32768];
    let length =
        unsafe { GetFinalPathNameByHandleW(handle, name.as_mut_ptr(), name.len() as u32, volume) };
    if length == 0 {
        return Err(error());
    }
    if length as usize >= name.len() {
        return Err("The destination path is too long".into());
    }
    name.truncate(length as usize);
    Ok(name)
}
fn native_open(
    path: &Path,
    access: u32,
    share: u32,
    disposition: u32,
    flags: u32,
) -> Result<File, String> {
    let text = path.to_str().ok_or("Invalid destination path")?;
    let mut name: Vec<u16> = format!(r"\\?\{text}").encode_utf16().collect();
    name.push(0);
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            share,
            null(),
            disposition,
            flags,
            null_mut(),
        )
    };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(error());
    }
    Ok(unsafe { File::from_raw_handle(raw) })
}
fn check_links(file: &File) -> Result<(), String> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(error());
    }
    if info.nNumberOfLinks != 1 {
        return Err("The saved file has an unexpected hard link".into());
    }
    Ok(())
}

fn checked_target(
    path: &Path,
    protected: &ProtectedPathsSnapshot,
) -> Result<(PathBuf, WindowsPinnedDirectory), String> {
    let path = plain_path(path)?;
    if path.components().any(|part| {
        part.as_os_str()
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case(".polaris"))
    }) {
        return Err("Cannot export into Polaris state storage".into());
    }
    let parent = path
        .parent()
        .ok_or("The storage destination has no parent")?;
    path.file_name()
        .ok_or("The storage destination has no filename")?;
    let pin = WindowsPinnedDirectory::open_existing(parent).map_err(|e| e.to_string())?;
    // Compare before resolving input names: 8.3 spellings and directory aliases
    // must not hide a protected destination from the confirmation or registry.
    let actual = final_path(pin.as_raw_handle(), VOLUME_NAME_DOS)?;
    let mut expected: Vec<u16> = r"\\?\".encode_utf16().collect();
    expected.extend(parent.as_os_str().encode_wide());
    if !same(&actual, &expected) {
        return Err("The destination directory has an alias or changed".into());
    }
    if protected
        .windows_contains_path(&path)
        .map_err(|e| e.to_string())?
        || protected.windows_identities().contains(&pin.identity())
    {
        return Err("The destination is authentication-protected".into());
    }
    pin.revalidate().map_err(|e| e.to_string())?;
    Ok((path, pin))
}

pub(super) fn destination(path: &Path) -> Result<PathBuf, String> {
    polaris_auth::protection::with_protected_paths(|protected| {
        checked_target(path, protected).map(|(path, _)| path)
    })
    .map_err(|_| "Cannot verify authentication protection".to_owned())?
}

pub(super) struct HeldDestination {
    path: PathBuf,
    parent: WindowsPinnedDirectory,
}

pub(super) fn hold_destination(path: &Path) -> Result<HeldDestination, String> {
    polaris_auth::protection::with_protected_paths(|protected| {
        checked_target(path, protected).map(|(path, parent)| HeldDestination { path, parent })
    })
    .map_err(|_| "Cannot verify authentication protection".to_owned())?
}

impl HeldDestination {
    pub(super) fn is_within_project(&self, project: &Path) -> Result<bool, String> {
        let root = WindowsPinnedDirectory::open_existing(&plain_path(project)?)
            .map_err(|e| e.to_string())?;
        self.parent
            .is_within_directory(&root)
            .map_err(|e| e.to_string())
    }

    pub(super) fn parent_identity(&self) -> WindowsFileIdentity {
        self.parent.identity()
    }

    pub(super) fn write_new(&self, body: &str) -> Result<(), String> {
        polaris_auth::protection::with_protected_paths(|protected| {
            write_new_checked(&self.path, body, protected, &self.parent)
        })
        .map_err(|_| "Cannot verify authentication protection".to_owned())?
    }
}

fn write_new_checked(
    path: &Path,
    body: &str,
    protected: &ProtectedPathsSnapshot,
    confirmed_parent: &WindowsPinnedDirectory,
) -> Result<(), String> {
    if body.len() > MAX_CONTENT {
        return Err("Saved content exceeds 16 MiB".into());
    }
    let (path, parent) = checked_target(path, protected)?;
    confirmed_parent.revalidate().map_err(|e| e.to_string())?;
    if parent.identity() != confirmed_parent.identity() {
        return Err("The confirmed destination directory changed".into());
    }
    let parent_path = path.parent().ok_or("The destination has no parent")?;
    let directory = native_open(
        parent_path,
        GENERIC_WRITE | FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    if !parent
        .matches_directory_file(&directory)
        .map_err(|e| e.to_string())?
    {
        return Err("The destination directory changed".into());
    }
    let mut expected = final_path(parent.as_raw_handle(), VOLUME_NAME_GUID)?;
    if expected.last() != Some(&(b'\\' as u16)) {
        expected.push(b'\\' as u16);
    }
    expected.extend(
        path.file_name()
            .ok_or("The destination has no filename")?
            .encode_wide(),
    );
    // No WRITE or DELETE sharing: retain the new name and exclude another writer
    // through flush and readback. CREATE_NEW never opens an existing target.
    let mut file = native_open(
        &path,
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ,
        CREATE_NEW,
        FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let created = WindowsFileIdentity::from_file(&file).map_err(|e| e.to_string())?;
    check_links(&file)?;
    if !created.same_volume(parent.identity())
        || protected.windows_identities().contains(&created)
        || final_path(file.as_raw_handle(), VOLUME_NAME_GUID)? != expected
    {
        return Err("Cannot verify the new file destination".into());
    }
    parent.revalidate().map_err(|e| e.to_string())?;
    file.write_all(body.as_bytes())
        .and_then(|_| file.sync_all())
        .and_then(|_| directory.sync_all())
        .map_err(|e| e.to_string())?;
    file.rewind().map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take((MAX_CONTENT + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    check_links(&file)?;
    if bytes != body.as_bytes()
        || WindowsFileIdentity::from_file(&file).map_err(|e| e.to_string())? != created
        || final_path(file.as_raw_handle(), VOLUME_NAME_GUID)? != expected
        || !parent
            .matches_directory_file(&directory)
            .map_err(|e| e.to_string())?
    {
        return Err("Cannot verify the saved file identity or content".into());
    }
    parent.revalidate().map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempfile::TempDir {
        let root = std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT")
            .expect("Dedicated Windows fixture root required");
        let root = PathBuf::from(root);
        let pin = WindowsPinnedDirectory::open_existing(&root).expect("Non-reparse fixture root");
        let temp = tempfile::Builder::new()
            .prefix("tui-local-")
            .tempdir_in(&root)
            .unwrap();
        assert!(
            temp.path()
                .canonicalize()
                .unwrap()
                .starts_with(root.canonicalize().unwrap())
        );
        pin.revalidate().unwrap();
        temp
    }

    fn save_fixture(path: &Path, body: &str) -> Result<(), String> {
        let protected = ProtectedPathsSnapshot::default();
        let (_, parent) = checked_target(path, &protected)?;
        write_new_checked(path, body, &protected, &parent)
    }

    #[test]
    fn new_file_roundtrips_exact_utf8_and_empty_content() {
        for body in ["", "日本語のexport\nexact bytes 🦀\n"] {
            let temp = fixture();
            let path = temp.path().join("report.md");
            save_fixture(&path, body).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), body.as_bytes());
        }
    }

    #[test]
    fn existing_file_is_never_overwritten() {
        let temp = fixture();
        let path = temp.path().join("report.md");
        std::fs::write(&path, b"before").unwrap();
        assert!(save_fixture(&path, "replacement").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"before");
    }

    #[test]
    fn invalid_names_and_state_namespace_create_nothing() {
        let temp = fixture();
        for name in ["report.md:stream", "report.md.", "CON", r"..\outside.md"] {
            assert!(
                save_fixture(&temp.path().join(name), "body").is_err(),
                "{name}"
            );
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        let state = temp.path().join(".POLARIS");
        std::fs::create_dir(&state).unwrap();
        assert!(save_fixture(&state.join("report.md"), "body").is_err());
        assert_eq!(std::fs::read_dir(state).unwrap().count(), 0);
    }

    #[test]
    fn oversized_content_does_not_create_a_file() {
        let temp = fixture();
        let path = temp.path().join("report.md");
        assert!(save_fixture(&path, &"a".repeat(MAX_CONTENT + 1)).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn project_scope_uses_retained_native_ancestry() {
        let temp = fixture();
        let project = temp.path().join("project");
        let other = temp.path().join("project-other");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&other).unwrap();
        let target = project.join("report.md");
        let (path, parent) = checked_target(&target, &ProtectedPathsSnapshot::default()).unwrap();
        let held = HeldDestination { path, parent };
        assert!(held.is_within_project(&project).unwrap());
        assert!(held.is_within_project(temp.path()).unwrap());
        assert!(!held.is_within_project(&other).unwrap());
        let upper = PathBuf::from(project.to_str().unwrap().to_ascii_uppercase());
        assert!(held.is_within_project(&upper).unwrap());
    }

    #[test]
    fn uninitialized_auth_registry_refuses_before_creation() {
        const CHILD: &str = "POLARIS_TEST_LOCAL_FILE_WITHOUT_AUTH";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "local_actions::windows_file::tests::uninitialized_auth_registry_refuses_before_creation", "--nocapture"])
                .env(CHILD, "1").output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        let temp = fixture();
        let path = temp.path().join("report.md");
        let error = match hold_destination(&path) {
            Ok(_) => panic!("Uninitialized authentication must be refused"),
            Err(error) => error,
        };
        assert!(error.contains("authentication protection"));
        assert!(!path.exists());
    }

    #[test]
    fn confirmed_parent_is_held_and_another_parent_is_refused() {
        let temp = fixture();
        let first = temp.path().join("first");
        let other = temp.path().join("other");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&other).unwrap();
        let protected = ProtectedPathsSnapshot::default();
        let (_, parent) = checked_target(&first.join("report.md"), &protected).unwrap();
        assert!(std::fs::rename(&first, temp.path().join("replaced")).is_err());
        assert!(write_new_checked(&other.join("report.md"), "body", &protected, &parent).is_err());
        assert!(!other.join("report.md").exists());
        write_new_checked(&first.join("report.md"), "body", &protected, &parent).unwrap();
        assert_eq!(std::fs::read(first.join("report.md")).unwrap(), b"body");
    }
}
