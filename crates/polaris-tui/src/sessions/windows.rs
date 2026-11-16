//! Bounded, metadata-protected session reads. Never creates or repairs storage.
use crate::windows_paths::{final_path, plain_path, same};
use polaris_auth::{
    AuthError,
    protection::{
        ProtectedPathsSnapshot, WindowsFamilyDirectory, WindowsPinnedDirectory,
        with_protected_paths,
    },
};
use std::{
    io::{self, Read},
    mem::zeroed,
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle, VOLUME_NAME_DOS,
};

fn error(error: AuthError) -> io::Error {
    match error {
        AuthError::Io(error) => error,
        _ => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Cannot verify saved session protection",
        ),
    }
}

fn protected<R>(read: impl FnOnce(&ProtectedPathsSnapshot) -> io::Result<R>) -> io::Result<R> {
    with_protected_paths(read).map_err(error)?
}

fn directory(
    path: &Path,
    protection: &ProtectedPathsSnapshot,
) -> io::Result<(PathBuf, WindowsFamilyDirectory)> {
    let path = plain_path(path).map_err(io::Error::other)?;
    if protection.windows_contains_path(&path).map_err(error)? {
        return Err(error(AuthError::Protection));
    }
    let pin = WindowsPinnedDirectory::open_existing(&path).map_err(error)?;
    if protection.windows_identities().contains(&pin.identity()) {
        return Err(error(AuthError::Protection));
    }
    let actual = final_path(pin.as_raw_handle(), VOLUME_NAME_DOS).map_err(io::Error::other)?;
    let mut expected: Vec<u16> = r"\\?\".encode_utf16().collect();
    expected.extend(path.as_os_str().encode_wide());
    if !same(&actual, &expected) {
        return Err(super::list_error(
            "The saved session directory has an alias or changed",
        ));
    }
    let family = WindowsFamilyDirectory::open_existing(&path).map_err(error)?;
    if family.identity() != pin.identity() {
        return Err(error(AuthError::Protection));
    }
    pin.revalidate().map_err(error)?;
    Ok((path, family))
}

/// Retain the same directory through state/raw reads and summary metadata.
pub(super) struct SessionDirectory {
    path: PathBuf,
    family: WindowsFamilyDirectory,
    pin: WindowsPinnedDirectory,
}

impl SessionDirectory {
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        protected(|protection| Self::with_protection(path, protection))
    }

    fn with_protection(path: &Path, protection: &ProtectedPathsSnapshot) -> io::Result<Self> {
        let id = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| super::list_error("Invalid saved session ID"))?;
        polaris_memory::management::validate_session_id(id)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid saved session ID"))?;
        let (path, family) = directory(path, protection)?;
        let pin = WindowsPinnedDirectory::open_existing(&path).map_err(error)?;
        if pin.identity() != family.identity() {
            return Err(error(AuthError::Protection));
        }
        let value = Self { path, family, pin };
        value.revalidate()?;
        Ok(value)
    }

    fn revalidate(&self) -> io::Result<()> {
        self.pin.revalidate().map_err(error)?;
        self.family.revalidate().map_err(error)
    }

    pub(super) fn read(
        &self,
        name: &str,
        max: usize,
        total: &mut usize,
        total_max: usize,
    ) -> io::Result<Vec<u8>> {
        self.revalidate()?;
        let bytes = read_bounded_session_file(&self.path.join(name), max, total, total_max)?;
        self.revalidate()?;
        Ok(bytes)
    }

    pub(super) fn validate_supported(&self) -> io::Result<()> {
        self.revalidate()?;
        validate_v2_directory(&self.path)?;
        self.revalidate()
    }

    pub(super) fn modified(&self) -> io::Result<u128> {
        protected(|protection| self.modified_with_protection(protection))
    }

    fn modified_with_protection(&self, protection: &ProtectedPathsSnapshot) -> io::Result<u128> {
        self.revalidate()?;
        if protection
            .windows_contains_path(&self.path)
            .map_err(error)?
            || protection
                .windows_identities()
                .contains(&self.pin.identity())
        {
            return Err(error(AuthError::Protection));
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        if unsafe { GetFileInformationByHandle(self.pin.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        self.revalidate()?;
        let ticks = (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
            | u64::from(info.ftLastWriteTime.dwLowDateTime);
        let unix_ticks = ticks
            .checked_sub(116_444_736_000_000_000)
            .ok_or_else(|| super::list_error("Invalid saved session timestamp"))?;
        Ok(u128::from(unix_ticks / 10_000))
    }
}

pub(super) fn directory_entries(path: &Path, max: usize) -> io::Result<Vec<PathBuf>> {
    protected(|protection| entries_with_protection(path, max, protection))
}

fn entries_with_protection(
    path: &Path,
    max: usize,
    protection: &ProtectedPathsSnapshot,
) -> io::Result<Vec<PathBuf>> {
    let (path, family) = directory(path, protection)?;
    let mut entries = family
        .entries(max)
        .map_err(error)?
        .into_iter()
        .map(|entry| path.join(entry.name))
        .collect::<Vec<_>>();
    family.revalidate().map_err(error)?;
    entries.sort();
    Ok(entries)
}

pub(super) fn read_bounded_session_file(
    path: &Path,
    max: usize,
    total: &mut usize,
    total_max: usize,
) -> io::Result<Vec<u8>> {
    protected(|protection| read_with_protection(path, max, total, total_max, protection))
}

fn read_with_protection(
    path: &Path,
    max: usize,
    total: &mut usize,
    total_max: usize,
    protection: &ProtectedPathsSnapshot,
) -> io::Result<Vec<u8>> {
    let path = plain_path(path).map_err(io::Error::other)?;
    if protection.windows_contains_path(&path).map_err(error)? {
        return Err(error(AuthError::Protection));
    }
    let parent = path
        .parent()
        .ok_or_else(|| super::list_error("Invalid saved session parent"))?;
    let (_, family) = directory(parent, protection)?;
    let pin = WindowsPinnedDirectory::open_existing(parent).map_err(error)?;
    let name = path
        .file_name()
        .ok_or_else(|| super::list_error("Invalid saved filename"))?;
    let pinned = pin.open_file(name).map_err(error)?;
    if pin.identity() != family.identity()
        || protection.windows_identities().contains(&pinned.identity())
    {
        return Err(error(AuthError::Protection));
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    if unsafe { GetFileInformationByHandle(pinned.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if info.nNumberOfLinks != 1 {
        return Err(super::list_error(
            "Linked files cannot be read as saved sessions",
        ));
    }
    let actual = final_path(pinned.as_raw_handle(), VOLUME_NAME_DOS).map_err(io::Error::other)?;
    let mut expected: Vec<u16> = r"\\?\".encode_utf16().collect();
    expected.extend(path.as_os_str().encode_wide());
    if !same(&actual, &expected) {
        return Err(super::list_error(
            "The saved filename has an alias or changed",
        ));
    }
    let mut file = family.open_file(name, false, false).map_err(error)?;
    if file.identity()? != pinned.identity() {
        return Err(error(AuthError::Protection));
    }
    let before = file.version()?;
    let remaining = total_max
        .checked_sub(*total)
        .ok_or_else(|| super::list_error("Saved session total size exceeds the limit"))?;
    let max = max.min(remaining);
    if before.1 > max as u64 {
        return Err(super::list_error(
            "Saved session file exceeds the size limit",
        ));
    }
    let read_limit = max
        .checked_add(1)
        .ok_or_else(|| super::list_error("Invalid read limit"))?;
    let mut bytes = Vec::new();
    (&mut file)
        .take(read_limit as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > max || file.version()? != before {
        return Err(super::list_error(
            "The saved session changed or exceeds the read limit",
        ));
    }
    pinned.revalidate().map_err(error)?;
    family.revalidate().map_err(error)?;
    *total += bytes.len();
    Ok(bytes)
}

/// A Windows session cannot be selected through unsupported rewind metadata.
/// Repeat immediately before opening a picked candidate, not only when listing.
pub(crate) fn validate_v2_directory(path: &Path) -> io::Result<()> {
    protected(|protection| validate_v2_with_protection(path, protection))
}

fn validate_v2_with_protection(path: &Path, protection: &ProtectedPathsSnapshot) -> io::Result<()> {
    let (_, family) = directory(path, protection)?;
    for entry in family.entries(4096).map_err(error)? {
        let name = entry
            .name
            .to_str()
            .ok_or_else(|| super::list_error("Invalid saved filename"))?;
        if [
            "rewind-boundaries-v1.json",
            "workspace-head-binding-v1.json",
            "rewind-branch-v1.json",
        ]
        .iter()
        .any(|unsupported| name.eq_ignore_ascii_case(unsupported))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "File rewind is not available on Windows yet. No changes were made.",
            ));
        }
    }
    family.revalidate().map_err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use polaris_auth::protection::WindowsPrivateRoot;
    use std::{ffi::OsStr, io::Write};

    fn fixture() -> tempfile::TempDir {
        let base = std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT")
            .expect("Use a dedicated Windows fixture root");
        let root = tempfile::Builder::new()
            .prefix("tui-read-")
            .tempdir_in(base)
            .unwrap();
        WindowsPrivateRoot::create_new(&root.path().join("private")).unwrap();
        root
    }

    fn seed(path: &Path, name: &str, body: &[u8]) {
        let family = WindowsFamilyDirectory::open_existing(path).unwrap();
        let mut file = family.open_file(OsStr::new(name), true, true).unwrap();
        file.write_all(body).unwrap();
        file.sync_all().unwrap();
        drop(file);
        family.sync_all().unwrap();
    }

    #[test]
    fn native_session_census_and_utf8_read_are_bounded_and_read_only() {
        let fixture = fixture();
        let root = fixture.path().join("private");
        let body = "保存した本文 🦀\n".as_bytes();
        seed(&root, "raw.jsonl", body);
        let snapshot = ProtectedPathsSnapshot::default(); // Mechanical I/O only.
        assert_eq!(
            entries_with_protection(&root, 1, &snapshot).unwrap(),
            [root.join("raw.jsonl")]
        );
        let mut total = 0;
        assert_eq!(
            read_with_protection(
                &root.join("raw.jsonl"),
                body.len(),
                &mut total,
                body.len(),
                &snapshot
            )
            .unwrap(),
            body
        );
        assert_eq!(total, body.len());
        assert_eq!(std::fs::read(root.join("raw.jsonl")).unwrap(), body);
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
    }

    #[test]
    fn native_session_limits_and_missing_paths_fail_without_mutation() {
        let fixture = fixture();
        let root = fixture.path().join("private");
        seed(&root, "raw.jsonl", b"before");
        let snapshot = ProtectedPathsSnapshot::default();
        let mut total = 0;
        assert!(
            read_with_protection(&root.join("raw.jsonl"), 5, &mut total, 100, &snapshot).is_err()
        );
        assert_eq!(total, 0);
        assert!(entries_with_protection(&root, 0, &snapshot).is_err());
        let missing =
            read_with_protection(&root.join("missing.json"), 100, &mut total, 100, &snapshot)
                .unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(root.join("raw.jsonl")).unwrap(), b"before");
    }

    #[test]
    fn native_session_invalid_spelling_and_directory_files_are_refused() {
        let fixture = fixture();
        let root = fixture.path().join("private");
        seed(&root, "raw.jsonl", b"before");
        let snapshot = ProtectedPathsSnapshot::default();
        for path in [
            root.join("raw.jsonl:stream"),
            root.join("..\\private\\raw.jsonl"),
            root.clone(),
        ] {
            assert!(read_with_protection(&path, 100, &mut 0, 100, &snapshot).is_err());
        }
    }

    #[test]
    fn native_session_rewind_names_are_refused_without_repair() {
        for marker in [
            "rewind-boundaries-v1.json",
            "workspace-head-binding-v1.json",
            "rewind-branch-v1.json",
        ] {
            let fixture = fixture();
            let root = fixture.path().join("private");
            seed(&root, marker, b"retain unsupported marker");
            assert_eq!(
                validate_v2_with_protection(&root, &ProtectedPathsSnapshot::default())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::Unsupported
            );
            assert_eq!(
                std::fs::read(root.join(marker)).unwrap(),
                b"retain unsupported marker"
            );
        }
    }

    #[test]
    fn native_session_corrupt_legacy_text_is_not_truncated_or_repaired() {
        let fixture = fixture();
        let root = fixture.path().join("private");
        let original = b"invalid json\nretained tail\n";
        seed(&root, "legacy.jsonl", original);
        let bytes = read_with_protection(
            &root.join("legacy.jsonl"),
            100,
            &mut 0,
            100,
            &ProtectedPathsSnapshot::default(),
        )
        .unwrap();
        assert!(super::super::parse_legacy_messages(&bytes, 20).is_err());
        assert_eq!(std::fs::read(root.join("legacy.jsonl")).unwrap(), original);
    }

    #[test]
    fn native_session_production_reads_require_auth_registry_before_io() {
        let fixture = fixture();
        let missing = fixture.path().join("private/missing.jsonl");
        assert_eq!(
            read_bounded_session_file(&missing, 100, &mut 0, 100)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            directory_entries(&missing, 10).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn native_session_invalid_id_is_refused_before_candidate_body_reads() {
        let fixture = fixture();
        let root = fixture.path().join("private");
        let parent = WindowsFamilyDirectory::open_existing(&root).unwrap();
        parent.child(OsStr::new("bad.id"), true).unwrap();
        let candidate = root.join("bad.id");
        seed(&candidate, "state.json", b"retain invalid candidate body");
        match SessionDirectory::with_protection(&candidate, &ProtectedPathsSnapshot::default()) {
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::InvalidInput),
            Ok(_) => panic!("An invalid ID must never produce a readable session capability"),
        }
        assert_eq!(
            std::fs::read(candidate.join("state.json")).unwrap(),
            b"retain invalid candidate body"
        );
    }

    #[test]
    fn native_session_timestamp_uses_the_retained_directory_and_blocks_replacement() {
        let fixture = fixture();
        let root = fixture.path().join("private");
        seed(&root, "state.json", b"retain");
        let snapshot = ProtectedPathsSnapshot::default();
        let held = SessionDirectory::with_protection(&root, &snapshot).unwrap();
        let expected = std::fs::metadata(&root)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let target = fixture.path().join("moved");
        let canonical_fixture = fixture.path().canonicalize().unwrap();
        assert!(root.canonicalize().unwrap().starts_with(&canonical_fixture));
        assert_eq!(
            target.parent().unwrap().canonicalize().unwrap(),
            canonical_fixture
        );
        assert!(std::fs::rename(&root, &target).is_err());
        assert_eq!(held.modified_with_protection(&snapshot).unwrap(), expected);
        assert_eq!(std::fs::read(root.join("state.json")).unwrap(), b"retain");
    }
}
