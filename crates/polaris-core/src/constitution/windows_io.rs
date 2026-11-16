//! Retained native reads shared by Windows rules and their bounded cache.
use polaris_auth::{
    AuthError,
    protection::{
        ProtectedPathsSnapshot, WindowsFileIdentity, WindowsPinnedDirectory, WindowsPinnedFile,
        validate_windows_absolute_path,
    },
};
use std::{
    ffi::OsString,
    io,
    mem::{size_of, zeroed},
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
};

pub(super) fn denied() -> io::Error {
    io::Error::other("AGENTS source or cache is unsafe, changed, or unavailable")
}
pub(super) fn error(error: AuthError) -> io::Error {
    match error {
        AuthError::Io(error) => error,
        _ => denied(),
    }
}
pub(super) fn plain(path: &Path) -> io::Result<PathBuf> {
    let text = path.to_str().ok_or_else(denied)?;
    let path = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text));
    validate_windows_absolute_path(&path).map_err(|_| denied())?;
    if path.as_os_str().len() > 16384 || path.components().count() > 256 {
        return Err(denied());
    }
    Ok(path)
}
pub(super) fn spelling(pin: &impl AsRawHandle, path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    let mut actual = vec![0u16; 32768];
    let n = unsafe {
        GetFinalPathNameByHandleW(
            pin.as_raw_handle(),
            actual.as_mut_ptr(),
            actual.len() as u32,
            VOLUME_NAME_DOS,
        )
    };
    if n == 0 || n as usize >= actual.len() {
        return Err(denied());
    }
    actual.truncate(n as usize);
    let expected: Vec<u16> = r"\\?\"
        .encode_utf16()
        .chain(path.as_os_str().encode_wide())
        .collect();
    if unsafe {
        CompareStringOrdinal(
            actual.as_ptr(),
            actual.len() as i32,
            expected.as_ptr(),
            expected.len() as i32,
            1,
        )
    } != CSTR_EQUAL
    {
        return Err(denied());
    }
    Ok(())
}
fn blocked(
    path: &Path,
    id: WindowsFileIdentity,
    protection: &ProtectedPathsSnapshot,
) -> io::Result<()> {
    if polaris_tools::path_policy::is_denied(path)
        || protection.windows_contains_path(path).map_err(error)?
        || protection.windows_identities().contains(&id)
    {
        return Err(denied());
    }
    Ok(())
}
#[derive(Clone)]
pub(super) struct Source {
    pub(super) path: PathBuf,
    ancestors: Vec<(PathBuf, WindowsPinnedDirectory)>,
    remaining: Vec<OsString>,
}
impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}
impl Source {
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        let path = plain(path)?;
        if polaris_tools::path_policy::is_denied(&path) {
            return Err(denied());
        }
        let root = path.ancestors().last().ok_or_else(denied)?;
        let mut prefix = root.to_path_buf();
        let mut parent = WindowsPinnedDirectory::open_existing(root).map_err(error)?;
        spelling(&parent, root)?;
        let mut ancestors = vec![(prefix.clone(), parent.clone())];
        let components: Vec<OsString> = path
            .strip_prefix(root)
            .map_err(|_| denied())?
            .iter()
            .map(OsString::from)
            .collect();
        if components.is_empty() {
            return Err(denied());
        }
        let mut index = 0;
        while index + 1 < components.len() {
            prefix.push(&components[index]);
            if polaris_tools::path_policy::is_denied(&prefix) {
                return Err(denied());
            }
            match parent.child(&components[index]) {
                Ok(next) => {
                    spelling(&next, &prefix)?;
                    ancestors.push((prefix.clone(), next.clone()));
                    parent = next;
                    index += 1;
                }
                Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(error(e)),
            }
        }
        let source = Self {
            path,
            ancestors,
            remaining: components[index..].to_vec(),
        };
        source.verify()?;
        Ok(source)
    }
    fn verify(&self) -> io::Result<WindowsPinnedDirectory> {
        verify_ancestors(&self.ancestors)
    }
    pub(super) fn read(
        &self,
        protection: &ProtectedPathsSnapshot,
        max: usize,
    ) -> io::Result<Observed> {
        let mut parent = self.verify()?;
        for (path, pin) in &self.ancestors {
            blocked(path, pin.identity(), protection)?;
        }
        let mut ancestors = self.ancestors.clone();
        let mut prefix = ancestors.last().ok_or_else(denied)?.0.clone();
        for (index, name) in self.remaining.iter().enumerate() {
            prefix.push(name);
            if polaris_tools::path_policy::is_denied(&prefix)
                || protection.windows_contains_path(&prefix).map_err(error)?
            {
                return Err(denied());
            }
            let directory = index + 1 < self.remaining.len();
            if directory {
                match parent.child(name) {
                    Ok(next) => {
                        spelling(&next, &prefix)?;
                        blocked(&prefix, next.identity(), protection)?;
                        ancestors.push((prefix.clone(), next.clone()));
                        parent = next;
                    }
                    Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                        return Ok(Observed::missing(prefix, ancestors, true));
                    }
                    Err(e) => return Err(error(e)),
                }
            } else {
                let file = match parent.open_file(name) {
                    Ok(file) => file,
                    Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                        return Ok(Observed::missing(prefix, ancestors, false));
                    }
                    Err(e) => return Err(error(e)),
                };
                spelling(&file, &prefix)?;
                blocked(&prefix, file.identity(), protection)?;
                let before = version(&file, max)?;
                let bytes = file.read_bytes(max).map_err(error)?;
                if bytes.len() as u64 != before.length || version(&file, max)? != before {
                    return Err(denied());
                }
                let observed = Observed {
                    path: prefix,
                    ancestors,
                    file: Some((file, before)),
                    missing_directory: false,
                    body: String::from_utf8(bytes).map_err(|_| denied())?,
                    max,
                };
                observed.verify()?;
                return Ok(observed);
            }
        }
        Err(denied())
    }
}
fn verify_ancestors(
    ancestors: &[(PathBuf, WindowsPinnedDirectory)],
) -> io::Result<WindowsPinnedDirectory> {
    let (root, _) = ancestors.first().ok_or_else(denied)?;
    let mut current = WindowsPinnedDirectory::open_existing(root).map_err(error)?;
    for (index, (path, expected)) in ancestors.iter().enumerate() {
        if index != 0 {
            current = current
                .child(path.file_name().ok_or_else(denied)?)
                .map_err(error)?;
        }
        expected.revalidate().map_err(error)?;
        current.revalidate().map_err(error)?;
        spelling(&current, path)?;
        if current.identity() != expected.identity() {
            return Err(denied());
        }
    }
    Ok(current)
}
#[derive(Eq, PartialEq)]
struct Version {
    id: WindowsFileIdentity,
    length: u64,
    attributes: u32,
    modified: u64,
    changed: i64,
}
fn version(file: &WindowsPinnedFile, max: usize) -> io::Result<Version> {
    file.revalidate().map_err(error)?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
    let mut basic: FILE_BASIC_INFO = unsafe { zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
        || unsafe {
            GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let length = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    if info.nNumberOfLinks != 1 || length > max as u64 {
        return Err(denied());
    }
    file.revalidate().map_err(error)?;
    Ok(Version {
        id: file.identity(),
        length,
        attributes: info.dwFileAttributes,
        modified: (u64::from(info.ftLastWriteTime.dwHighDateTime) << 32)
            | u64::from(info.ftLastWriteTime.dwLowDateTime),
        changed: basic.ChangeTime,
    })
}
pub(super) struct Observed {
    path: PathBuf,
    ancestors: Vec<(PathBuf, WindowsPinnedDirectory)>,
    file: Option<(WindowsPinnedFile, Version)>,
    missing_directory: bool,
    pub(super) body: String,
    max: usize,
}
impl Observed {
    fn missing(
        path: PathBuf,
        ancestors: Vec<(PathBuf, WindowsPinnedDirectory)>,
        directory: bool,
    ) -> Self {
        Self {
            path,
            ancestors,
            file: None,
            missing_directory: directory,
            body: String::new(),
            max: 0,
        }
    }
    pub(super) fn verify(&self) -> io::Result<()> {
        let parent = verify_ancestors(&self.ancestors)?;
        let name = self.path.file_name().ok_or_else(denied)?;
        match &self.file {
            Some((held, expected)) => {
                let named = parent.open_file(name).map_err(error)?;
                spelling(&named, &self.path)?;
                if version(held, self.max)? != *expected || version(&named, self.max)? != *expected
                {
                    return Err(denied());
                }
                Ok(())
            }
            None => {
                let absent = if self.missing_directory {
                    parent.child(name).map(|_| ())
                } else {
                    parent.open_file(name).map(|_| ())
                };
                match absent {
                    Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                    _ => Err(denied()),
                }
            }
        }
    }
}
