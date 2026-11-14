//! Windows legacy admission only. No Unix V2 anchor or migration authority.
use polaris_auth::protection::{
    WindowsPinnedDirectory, WindowsPinnedFile, WindowsPrivateRoot, trusted_windows_user_home,
};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub const GATE_FILE: &str = "mcp-entry-gate-v2.json";
pub const GATE_LOCK: &str = "mcp-entry-gate-v2.lock";
pub const ENTRY_MANIFEST: &str = "mcp-entry-identities-v2.json";
const MAX_BINARY_BYTES: usize = 256 * 1024 * 1024;

/// Closed diagnostics: neither OS paths nor authentication data are reflected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WindowsEntryError {
    #[error("windows_entry_home_unavailable")]
    Home,
    #[error("windows_entry_identity_unavailable")]
    Identity,
    #[error("windows_entry_v2_or_invalid_state")]
    InvalidGate,
    #[error("windows_entry_storage")]
    Storage,
}

fn missing(error: &polaris_auth::AuthError) -> bool {
    matches!(error, polaris_auth::AuthError::Io(error) if error.kind() == std::io::ErrorKind::NotFound)
}

/// Retains the real home, private state root and read-only executable handles.
/// The executable's sharing contract excludes writers, deletion and replacement
/// for the entire admission lifetime, including after its initial hash check.
pub struct WindowsLegacyEntryKernel {
    home_path: PathBuf,
    home: WindowsPinnedDirectory,
    root: Mutex<Option<WindowsPrivateRoot>>,
    image: WindowsPinnedFile,
    image_sha256: [u8; 32],
    refused: AtomicBool,
}

impl WindowsLegacyEntryKernel {
    #[cfg(test)]
    pub(crate) fn enter_fixture(home: &Path, image: &Path) -> Result<Self, WindowsEntryError> {
        Self::enter_paths(home, image)
    }
    /// Production callers cannot supply argv, environment or a fixture as home.
    pub fn enter_current() -> Result<Self, WindowsEntryError> {
        let home = trusted_windows_user_home().map_err(|_| WindowsEntryError::Home)?;
        let image = std::env::current_exe().map_err(|_| WindowsEntryError::Identity)?;
        Self::enter_paths(&home, &image)
    }

    fn enter_paths(home_path: &Path, image_path: &Path) -> Result<Self, WindowsEntryError> {
        let home = WindowsPinnedDirectory::open_existing(home_path)
            .map_err(|_| WindowsEntryError::Home)?;
        let image_parent = WindowsPinnedDirectory::open_existing(
            image_path.parent().ok_or(WindowsEntryError::Identity)?,
        )
        .map_err(|_| WindowsEntryError::Identity)?;
        let image = image_parent
            .open_file(image_path.file_name().ok_or(WindowsEntryError::Identity)?)
            .map_err(|_| WindowsEntryError::Identity)?;
        let bytes = image
            .read_bytes(MAX_BINARY_BYTES)
            .map_err(|_| WindowsEntryError::Identity)?;
        if bytes.is_empty() {
            return Err(WindowsEntryError::Identity);
        }
        let image_sha256 = Sha256::digest(&bytes).into();
        drop(bytes);
        let entry = Self {
            home_path: home_path.to_owned(),
            home,
            root: Mutex::new(None),
            image,
            image_sha256,
            refused: AtomicBool::new(false),
        };
        entry.verify()?;
        Ok(entry)
    }

    pub fn binary_sha256(&self) -> [u8; 32] {
        self.image_sha256
    }

    /// Call before each mutation, provider dispatch and child launch. Discovery
    /// of a newly created private root pins it; this never creates or repairs it.
    pub fn verify(&self) -> Result<(), WindowsEntryError> {
        if self.refused.load(Ordering::Acquire) {
            return Err(WindowsEntryError::InvalidGate);
        }
        let result = self.verify_inner();
        if result.is_err() {
            self.refused.store(true, Ordering::Release);
        }
        result
    }

    fn verify_inner(&self) -> Result<(), WindowsEntryError> {
        self.home
            .revalidate()
            .map_err(|_| WindowsEntryError::Home)?;
        self.image
            .revalidate()
            .map_err(|_| WindowsEntryError::Identity)?;
        let mut root = self.root.lock().map_err(|_| WindowsEntryError::Storage)?;
        let named = match self.home.child(OsStr::new(".polaris")) {
            Err(error) if missing(&error) && root.is_none() => return Ok(()),
            result => result.map_err(|_| WindowsEntryError::InvalidGate)?,
        };
        if root.is_none() {
            let private = WindowsPrivateRoot::open_existing(&self.home_path.join(".polaris"))
                .map_err(|_| WindowsEntryError::InvalidGate)?;
            if private.identity() != named.identity() {
                return Err(WindowsEntryError::InvalidGate);
            }
            *root = Some(private);
        }
        let private = root.as_ref().ok_or(WindowsEntryError::InvalidGate)?;
        if private.identity() != named.identity() {
            return Err(WindowsEntryError::InvalidGate);
        }
        private
            .revalidate()
            .map_err(|_| WindowsEntryError::InvalidGate)?;
        for name in [GATE_FILE, GATE_LOCK, ENTRY_MANIFEST] {
            // Only genuine absence is legacy. An existing file, directory,
            // unreadable entry or reparse point is a refusal without body I/O.
            match private.directory().open_file(OsStr::new(name)) {
                Err(error) if missing(&error) => {}
                _ => return Err(WindowsEntryError::InvalidGate),
            }
        }
        private
            .revalidate()
            .map_err(|_| WindowsEntryError::InvalidGate)?;
        self.home
            .revalidate()
            .map_err(|_| WindowsEntryError::Home)?;
        self.image
            .revalidate()
            .map_err(|_| WindowsEntryError::Identity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::windows::fs::OpenOptionsExt};

    struct Fixture {
        dir: tempfile::TempDir,
        home: PathBuf,
        image: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let mut builder = tempfile::Builder::new();
            builder.prefix("m1e-entry-");
            let dir = match std::env::var_os("POLARIS_WINDOWS_TEST_ROOT") {
                Some(root) => builder.tempdir_in(root),
                None => builder.tempdir(),
            }
            .unwrap();
            let home = dir.path().join("home");
            fs::create_dir(&home).unwrap();
            let image = dir.path().join("image.exe");
            fs::write(&image, b"disposable executable identity fixture").unwrap();
            Self { dir, home, image }
        }
        fn private(&self) -> WindowsPrivateRoot {
            WindowsPrivateRoot::create_new(&self.home.join(".polaris")).unwrap()
        }
        fn enter(&self) -> Result<WindowsLegacyEntryKernel, WindowsEntryError> {
            WindowsLegacyEntryKernel::enter_paths(&self.home, &self.image)
        }
    }

    #[test]
    fn windows_m1e_legacy_without_state_is_positive_and_creates_nothing() {
        let fixture = Fixture::new();
        let entry = fixture.enter().unwrap();
        assert_eq!(
            entry.binary_sha256(),
            Sha256::digest(fs::read(&fixture.image).unwrap()).as_slice()
        );
        entry.verify().unwrap();
        assert!(!fixture.home.join(".polaris").exists());
        drop(entry);
        assert_eq!(fs::read_dir(&fixture.home).unwrap().count(), 0);
    }

    #[test]
    fn windows_m1e_private_legacy_is_positive_and_preserves_existing_data() {
        let fixture = Fixture::new();
        let private = fixture.private();
        let mut file = private.create_file(OsStr::new("unrelated.json")).unwrap();
        file.write_all(b"unchanged unrelated state").unwrap();
        drop(file);
        let entry = fixture.enter().unwrap();
        entry.verify().unwrap();
        assert_eq!(
            fs::read(fixture.home.join(".polaris/unrelated.json")).unwrap(),
            b"unchanged unrelated state"
        );
        drop(entry);
        assert_eq!(
            fs::read_dir(fixture.home.join(".polaris")).unwrap().count(),
            1
        );
    }

    #[test]
    fn windows_m1e_every_nonempty_artifact_subset_refuses_without_repair() {
        for subset in 1..8 {
            let fixture = Fixture::new();
            let private = fixture.private();
            let names = [GATE_FILE, GATE_LOCK, ENTRY_MANIFEST];
            for (index, name) in names.iter().enumerate() {
                if subset & (1 << index) != 0 {
                    let mut file = private.create_file(OsStr::new(name)).unwrap();
                    file.write_all(b"invalid fixture bytes").unwrap();
                }
            }
            assert!(matches!(
                fixture.enter(),
                Err(WindowsEntryError::InvalidGate)
            ));
            for (index, name) in names.iter().enumerate() {
                let path = fixture.home.join(".polaris").join(name);
                if subset & (1 << index) == 0 {
                    assert!(!path.exists());
                } else {
                    assert_eq!(fs::read(path).unwrap(), b"invalid fixture bytes");
                }
            }
        }
    }

    #[test]
    fn windows_m1e_late_artifact_stops_dispatch_after_positive_admission() {
        for name in [GATE_FILE, GATE_LOCK, ENTRY_MANIFEST] {
            let fixture = Fixture::new();
            let private = fixture.private();
            let entry = fixture.enter().unwrap();
            entry.verify().unwrap();
            drop(private.create_file(OsStr::new(name)).unwrap());
            assert_eq!(entry.verify(), Err(WindowsEntryError::InvalidGate));
        }
    }

    #[test]
    fn windows_m1e_new_private_root_is_pinned_before_later_verification() {
        let fixture = Fixture::new();
        let entry = fixture.enter().unwrap();
        let private = fixture.private();
        entry.verify().unwrap();
        drop(private.create_file(OsStr::new(ENTRY_MANIFEST)).unwrap());
        assert_eq!(entry.verify(), Err(WindowsEntryError::InvalidGate));
    }

    #[test]
    fn windows_m1e_refusal_remains_latched_after_artifact_is_removed() {
        let fixture = Fixture::new();
        let private = fixture.private();
        let entry = fixture.enter().unwrap();
        drop(private.create_file(OsStr::new(GATE_FILE)).unwrap());
        assert_eq!(entry.verify(), Err(WindowsEntryError::InvalidGate));
        fs::remove_file(fixture.home.join(".polaris").join(GATE_FILE)).unwrap();
        assert_eq!(entry.verify(), Err(WindowsEntryError::InvalidGate));
    }

    #[test]
    fn windows_m1e_unprivate_root_and_non_file_artifact_refuse() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.home.join(".polaris")).unwrap();
        assert!(matches!(
            fixture.enter(),
            Err(WindowsEntryError::InvalidGate)
        ));
        let fixture = Fixture::new();
        let _private = fixture.private();
        fs::create_dir(fixture.home.join(".polaris").join(GATE_FILE)).unwrap();
        assert!(matches!(
            fixture.enter(),
            Err(WindowsEntryError::InvalidGate)
        ));
    }

    #[test]
    fn windows_m1e_unreadable_artifact_is_not_treated_as_absent() {
        let fixture = Fixture::new();
        let private = fixture.private();
        drop(private.create_file(OsStr::new(GATE_LOCK)).unwrap());
        let _locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(fixture.home.join(".polaris").join(GATE_LOCK))
            .unwrap();
        assert!(matches!(
            fixture.enter(),
            Err(WindowsEntryError::InvalidGate)
        ));
    }

    #[test]
    fn windows_m1e_retained_handles_prevent_home_root_and_image_exchange() {
        let fixture = Fixture::new();
        let _private = fixture.private();
        let entry = fixture.enter().unwrap();
        assert!(fs::rename(&fixture.image, fixture.dir.path().join("old.exe")).is_err());
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .open(&fixture.image)
                .is_err()
        );
        assert!(fs::rename(&fixture.home, fixture.dir.path().join("old-home")).is_err());
        assert!(
            fs::rename(
                fixture.home.join(".polaris"),
                fixture.home.join("old-state")
            )
            .is_err()
        );
        entry.verify().unwrap();
        drop(entry);
        fs::rename(&fixture.image, fixture.dir.path().join("old.exe")).unwrap();
        assert!(matches!(fixture.enter(), Err(WindowsEntryError::Identity)));
    }

    #[test]
    fn windows_m1e_empty_missing_and_directory_images_refuse() {
        let fixture = Fixture::new();
        fs::write(&fixture.image, []).unwrap();
        assert!(matches!(fixture.enter(), Err(WindowsEntryError::Identity)));
        fs::remove_file(&fixture.image).unwrap();
        assert!(matches!(fixture.enter(), Err(WindowsEntryError::Identity)));
        fs::create_dir(&fixture.image).unwrap();
        assert!(matches!(fixture.enter(), Err(WindowsEntryError::Identity)));
    }
}
