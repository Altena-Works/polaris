//! Windows session writes use the existing project lease, not file rewind.
use polaris_core::project_mutation::{
    ProjectActivityLeaseV1, ProjectMutationError, ProjectMutationLeaseV1, ProjectMutationOwnerV1,
};
use std::path::{Path, PathBuf};

pub(crate) struct WindowsWorkspaceOwner {
    project: PathBuf,
    owner: ProjectMutationOwnerV1,
}

impl WindowsWorkspaceOwner {
    pub(crate) fn open(cwd: &Path, state: &Path) -> Result<Self, String> {
        let project = polaris_core::project::resolve_root(cwd);
        let owner = ProjectMutationOwnerV1::for_project(&project).map_err(|e| e.to_string())?;
        let lease = owner.try_mutation().map_err(|e| e.to_string())?;
        // The caller cannot pair a project writer with another state journal.
        // Startup recovery and C10 also validate the lease's native project
        // binding; path strings alone never provide mutation authority.
        if lease.store_root() != state.join("rewind-workspace") {
            return Err("Project writer and session state directories differ".into());
        }
        drop(lease);
        Ok(Self { project, owner })
    }

    pub(crate) fn project_root(&self) -> &Path {
        &self.project
    }

    pub(crate) fn try_mutation(&self) -> Result<ProjectMutationLeaseV1, ProjectMutationError> {
        self.owner.try_mutation()
    }

    pub(crate) fn try_activity(&self) -> Result<ProjectActivityLeaseV1, ProjectMutationError> {
        self.owner.try_activity()
    }
}

/// Bootstrap only beneath an existing private state root. Existing loose
/// directories and file collisions are refused without changing their DACLs.
pub(crate) fn ensure_private_directory(path: &Path) -> Result<PathBuf, String> {
    use crate::windows_paths::{final_path, plain_path, same};
    use polaris_auth::{
        AuthError,
        protection::{WindowsFamilyDirectory, WindowsPinnedDirectory},
    };
    use std::os::windows::{ffi::OsStrExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::VOLUME_NAME_DOS;

    let path = plain_path(path)?;
    let parent = path.parent().ok_or("Invalid admission root parent")?;
    let name = path.file_name().ok_or("Invalid admission root name")?;
    let pin = WindowsPinnedDirectory::open_existing(parent).map_err(|e| e.to_string())?;
    let actual = final_path(pin.as_raw_handle(), VOLUME_NAME_DOS)?;
    let mut expected = r"\\?\".encode_utf16().collect::<Vec<_>>();
    expected.extend(parent.as_os_str().encode_wide());
    if !same(&actual, &expected) {
        return Err("The admission root parent has an alias or changed".into());
    }
    let family = WindowsFamilyDirectory::open_existing(parent).map_err(|e| e.to_string())?;
    if family.identity() != pin.identity() {
        return Err("The admission root parent changed".into());
    }
    let child = match family.child(name, false) {
        Ok(child) => child,
        Err(AuthError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            let child = match family.child(name, true) {
                Ok(child) => child,
                Err(AuthError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    family.child(name, false).map_err(|e| e.to_string())?
                }
                Err(error) => return Err(error.to_string()),
            };
            child.sync_all().map_err(|e| e.to_string())?;
            family.sync_all().map_err(|e| e.to_string())?;
            child
        }
        Err(error) => return Err(error.to_string()),
    };
    child.revalidate().map_err(|e| e.to_string())?;
    family.revalidate().map_err(|e| e.to_string())?;
    pin.revalidate().map_err(|e| e.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use polaris_auth::protection::{WindowsFamilyDirectory, WindowsPrivateRoot};
    use std::{ffi::OsStr, io::Write};

    fn fixture() -> tempfile::TempDir {
        let base = std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT")
            .expect("Use a dedicated Windows fixture root");
        let root = tempfile::Builder::new()
            .prefix("tui-runtime-")
            .tempdir_in(base)
            .unwrap();
        WindowsPrivateRoot::create_new(&root.path().join("private")).unwrap();
        root
    }

    #[test]
    fn windows_runtime_admission_root_creates_and_reopens_private_native_identity() {
        let fixture = fixture();
        let path = fixture.path().join("private").join("tui-admissions-v1");
        assert_eq!(ensure_private_directory(&path).unwrap(), path);
        let family = WindowsFamilyDirectory::open_existing(&path).unwrap();
        let identity = family.identity();
        let mut file = family
            .open_file(OsStr::new("retained"), true, true)
            .unwrap();
        file.write_all(b"retained").unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(ensure_private_directory(&path).unwrap(), path);
        assert_eq!(
            WindowsFamilyDirectory::open_existing(&path)
                .unwrap()
                .identity(),
            identity
        );
        assert_eq!(std::fs::read(path.join("retained")).unwrap(), b"retained");
    }

    #[test]
    fn windows_runtime_admission_root_refuses_loose_child_without_repair() {
        let fixture = fixture();
        let path = fixture.path().join("private").join("tui-admissions-v1");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("retained"), b"retained").unwrap();
        assert!(WindowsPrivateRoot::open_existing(&path).is_err());
        assert!(ensure_private_directory(&path).is_err());
        assert!(WindowsPrivateRoot::open_existing(&path).is_err());
        assert_eq!(std::fs::read(path.join("retained")).unwrap(), b"retained");
    }

    #[test]
    fn windows_runtime_admission_root_refuses_file_collision_without_replacement() {
        let fixture = fixture();
        let root = fixture.path().join("private");
        let family = WindowsFamilyDirectory::open_existing(&root).unwrap();
        let mut file = family
            .open_file(OsStr::new("tui-admissions-v1"), true, true)
            .unwrap();
        file.write_all(b"retained").unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert!(ensure_private_directory(&root.join("tui-admissions-v1")).is_err());
        assert_eq!(
            std::fs::read(root.join("tui-admissions-v1")).unwrap(),
            b"retained"
        );
    }
}
