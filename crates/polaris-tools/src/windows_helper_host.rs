//! Host-only staging and bounded native helper dispatch. Ordinary TUI admission
//! remains closed until the full Windows native acceptance gates are met.
use crate::{
    entry_kernel::WindowsLegacyEntryKernel,
    windows_helper::{self, Operation, Outcome, Request},
};
use polaris_auth::{
    AuthError,
    protection::{WindowsPinnedDirectory, WindowsPrivateRoot},
};
use polaris_sandbox::{
    ControlledEnd, ControlledOutcome, SandboxError, SandboxMode, SandboxPolicy,
    windows::{
        self, HelperLaunch, HostHelperGuard,
        grants::{ExecutionPermit, GrantJournal},
        helper::{self, HelperContext, HelperImage},
        profiles::BoundProfile,
    },
};
use std::{ffi::OsStr, io, path::Path, sync::Arc};
fn invalid(message: &str) -> io::Error {
    io::Error::other(message.to_owned())
}
fn protected(error: AuthError) -> io::Error {
    invalid(&error.to_string())
}
fn absent(error: &AuthError) -> bool {
    matches!(error,AuthError::Io(e) if e.kind()==io::ErrorKind::NotFound)
}

pub struct StagedHelper {
    entry: Arc<WindowsLegacyEntryKernel>,
    state: WindowsPrivateRoot,
    directory: WindowsPinnedDirectory,
    source: HelperImage,
    image: Arc<HelperImage>,
    root: WindowsPinnedDirectory,
    mode: SandboxMode,
}
impl HostHelperGuard for StagedHelper {
    fn verify(&self) -> io::Result<()> {
        self.entry
            .verify()
            .map_err(|_| invalid("Host entry changed"))?;
        self.state.revalidate().map_err(protected)?;
        self.root.revalidate().map_err(protected)?;
        self.source.verify()?;
        self.image.verify_stage(self.state.directory())?;
        if self.source.proof().sha256 != self.image.proof().sha256 {
            return Err(invalid("Staged helper source digest differs"));
        }
        Ok(())
    }
}
impl StagedHelper {
    /// Diagnostic/dispatch spelling of the retained, verified helper image.
    /// This path alone never supplies a grant or launch authority.
    pub fn helper_path(&self) -> &Path {
        self.image.path()
    }

    pub fn prepare_current(
        entry: Arc<WindowsLegacyEntryKernel>,
        root: WindowsPinnedDirectory,
        mode: SandboxMode,
    ) -> Result<Arc<Self>, SandboxError> {
        windows::host_preflight()?;
        let _normal = helper::HelperToken::current(true)?;
        entry.verify().map_err(|_| {
            SandboxError::NotEnforced("Host entry unavailable before helper staging".into())
        })?;
        let exe = std::env::current_exe()?;
        let source = exe
            .parent()
            .ok_or_else(|| invalid("Host image has no parent"))?
            .join("polaris-helper.exe");
        Self::stage_at(
            entry,
            &source,
            &helper::trusted_local_app_data()?,
            root,
            mode,
        )
        .map_err(SandboxError::Io)
    }
    fn stage_at(
        entry: Arc<WindowsLegacyEntryKernel>,
        source: &Path,
        base: &Path,
        root: WindowsPinnedDirectory,
        mode: SandboxMode,
    ) -> io::Result<Arc<Self>> {
        entry
            .verify()
            .map_err(|_| invalid("Host entry unavailable"))?;
        let source = HelperImage::inspect(source)?;
        let digest = source.proof().sha256;
        let suffix: String = digest.iter().map(|v| format!("{v:02x}")).collect();
        let base_pin = WindowsPinnedDirectory::open_existing(base).map_err(protected)?;
        let base = helper::canonical_directory(&base_pin)?;
        let target = base.join(format!("polaris-helper-{suffix}"));
        let state_path = base.join("polaris-helper-state");
        let project = helper::canonical_directory(&root)?;
        if mode != SandboxMode::FullAccess
            && (helper::directory_contains(&project, &target)
                || helper::directory_contains(&project, &state_path))
        {
            return Err(invalid("Helper cache overlaps a confined project"));
        }
        let state = match WindowsPrivateRoot::open_existing(&state_path) {
            Ok(root) => root,
            Err(e) if absent(&e) => {
                WindowsPrivateRoot::create_child(&base_pin, OsStr::new("polaris-helper-state"))
                    .map_err(protected)?
            }
            Err(e) => return Err(protected(e)),
        };
        let lock = match state.open_file(OsStr::new("stage.lock")) {
            Ok(file) => file,
            Err(e) if absent(&e) => state
                .create_file(OsStr::new("stage.lock"))
                .map_err(protected)?,
            Err(e) => return Err(protected(e)),
        }
        .try_lock_exclusive()
        .map_err(protected)?;
        entry
            .verify()
            .map_err(|_| invalid("Host entry changed before staging"))?;
        let directory = match WindowsPinnedDirectory::open_existing(&target) {
            Ok(pin) => pin,
            Err(e) if absent(&e) => {
                let private = WindowsPrivateRoot::create_child(
                    &base_pin,
                    target
                        .file_name()
                        .ok_or_else(|| invalid("Invalid cache name"))?,
                )
                .map_err(protected)?;
                let temporary = format!("copy-{}.tmp", helper::operation_nonce()?);
                let mut file = private
                    .create_inheriting_staged_file(OsStr::new(&temporary))
                    .map_err(protected)?;
                file.write_all(&source.stage_bytes()?).map_err(protected)?;
                file.flush().map_err(protected)?;
                file.rename_no_clobber(private.directory(), OsStr::new("polaris-helper.exe"))
                    .map_err(protected)?;
                file.flush().map_err(protected)?;
                drop(file);
                private.directory().clone()
            }
            Err(e) => return Err(protected(e)),
        };
        let mut names: Vec<_> = std::fs::read_dir(&target)?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<Result<_, _>>()?;
        names.sort();
        if names != [OsStr::new("polaris-helper.exe").to_os_string()] {
            return Err(invalid(
                "Incomplete or unexpected helper cache contents; no repair performed",
            ));
        }
        let image = Arc::new(HelperImage::inspect(&target.join("polaris-helper.exe"))?);
        if image.proof().sha256 != digest {
            return Err(invalid("Existing helper cache differs; not overwritten"));
        }
        let staged = Arc::new(Self {
            entry,
            state,
            directory,
            source,
            image,
            root,
            mode,
        });
        staged.verify()?;
        drop(lock);
        Ok(staged)
    }
    pub fn grant_for_profile(
        &self,
        journal: &mut GrantJournal,
        profile: &BoundProfile,
    ) -> Result<String, SandboxError> {
        self.verify()?;
        if self.mode == SandboxMode::FullAccess || profile.root().identity() != self.root.identity()
        {
            return Err(SandboxError::NotEnforced(
                "Helper profile/root differs from staged host context".into(),
            ));
        }
        journal.ensure_readable(profile, &self.directory)
    }
    pub fn run(
        self: &Arc<Self>,
        policy: &SandboxPolicy,
        permit: Option<&ExecutionPermit>,
        operation: Operation,
        mut cancelled: impl FnMut() -> bool,
        mut authorized: impl FnMut() -> bool,
    ) -> Result<HelperExecution, SandboxError> {
        self.verify()?;
        if policy.mode() != self.mode {
            return Err(SandboxError::NotEnforced("Helper policy changed".into()));
        }
        let context = match permit {
            Some(permit) => {
                if permit.profile().root().identity() != self.root.identity() {
                    return Err(SandboxError::NotEnforced(
                        "Helper permit belongs to another root".into(),
                    ));
                }
                permit.require_readable_root(&self.directory)?;
                HelperContext::for_profile(permit.profile(), &self.image)?
            }
            None if self.mode == SandboxMode::FullAccess => HelperContext::for_full_access(
                &helper::canonical_directory(&self.root)?,
                &self.image,
            )?,
            None => {
                return Err(SandboxError::NotEnforced(
                    "Confined helper lacks an execution permit".into(),
                ));
            }
        };
        let request = Request {
            version: 1,
            id: helper::operation_nonce()?,
            context,
            operation,
        };
        let bytes = windows_helper::encode_request(&request)?;
        let input =
            String::from_utf8(bytes).map_err(|_| invalid("Invalid helper request encoding"))?;
        let guard: Arc<dyn HostHelperGuard> = self.clone();
        let launch = HelperLaunch {
            image: self.image.clone(),
            root: self.root.clone(),
            owner: guard,
        };
        let control = windows::run_helper_controlled(
            launch,
            permit,
            policy,
            &input,
            || cancelled() || self.verify().is_err(),
            || authorized() && self.verify().is_ok(),
        )?;
        let reply = if control.end == ControlledEnd::Exited
            && control.status.is_some_and(|status| status.success())
            && control.pending.is_none()
            && control.problem.is_none()
            && control.stdout_eof
            && control.stderr_eof
            && !control.stdout_truncated
            && !control.stderr_truncated
            && self.verify().is_ok()
        {
            windows_helper::decode_reply(control.stdout.as_bytes(), &request)
                .map(|reply| reply.outcome)
                .map_err(|_| "Helper reply unavailable or invalid".to_owned())
        } else {
            Err("Helper execution not confirmed successful".into())
        };
        Ok(HelperExecution { control, reply })
    }
}
#[must_use = "Retain the native owner until pending cleanup is confirmed"]
pub struct HelperExecution {
    pub control: ControlledOutcome,
    pub reply: Result<Outcome, String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    struct Fixture {
        _dir: tempfile::TempDir,
        local: PathBuf,
        project: WindowsPinnedDirectory,
        entry: Arc<WindowsLegacyEntryKernel>,
        source: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir_in(
                std::env::var_os("POLARIS_WINDOWS_HELPER_TEST_ROOT")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir),
            )
            .unwrap();
            let local = dir.path().join("local");
            let project = dir.path().join("project");
            let home = dir.path().join("home");
            for path in [&local, &project, &home] {
                std::fs::create_dir(path).unwrap();
            }
            let host = dir.path().join("host.exe");
            let source = dir.path().join("polaris-helper.exe");
            std::fs::write(&host, "fixture host identity").unwrap();
            std::fs::write(&source, "fixture helper identity").unwrap();
            let entry = Arc::new(WindowsLegacyEntryKernel::enter_fixture(&home, &host).unwrap());
            Self {
                _dir: dir,
                local,
                project: WindowsPinnedDirectory::open_existing(&project).unwrap(),
                entry,
                source,
            }
        }
        fn stage(&self) -> io::Result<Arc<StagedHelper>> {
            StagedHelper::stage_at(
                self.entry.clone(),
                &self.source,
                &self.local,
                self.project.clone(),
                SandboxMode::WorkspaceWrite,
            )
        }
    }
    #[test]
    fn windows_helper_host_unit_stage_reuses_verified_image_and_inheritance() {
        let f = Fixture::new();
        let first = f.stage().unwrap();
        let proof = first.image.proof();
        let second = f.stage().unwrap();
        assert_eq!(proof, second.image.proof());
        first.verify().unwrap();
        second.verify().unwrap();
    }
    #[test]
    fn windows_helper_host_unit_cache_drift_refuses_without_overwrite() {
        let f = Fixture::new();
        let stage = f.stage().unwrap();
        let path = stage.image.path().to_owned();
        drop(stage);
        std::fs::write(&path, "changed").unwrap();
        assert!(f.stage().is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"changed");
    }
    #[test]
    fn windows_helper_host_unit_project_overlap_refuses_before_state_creation() {
        let f = Fixture::new();
        let root = WindowsPinnedDirectory::open_existing(&f.local).unwrap();
        assert!(
            StagedHelper::stage_at(
                f.entry.clone(),
                &f.source,
                &f.local,
                root,
                SandboxMode::WorkspaceWrite
            )
            .is_err()
        );
        assert_eq!(std::fs::read_dir(&f.local).unwrap().count(), 0);
    }
    #[test]
    fn windows_helper_host_unit_native_host_preflight_precedes_real_cache() {
        if windows::host_preflight().is_err() {
            let f = Fixture::new();
            assert!(
                StagedHelper::prepare_current(f.entry, f.project, SandboxMode::WorkspaceWrite)
                    .is_err()
            );
            assert_eq!(std::fs::read_dir(&f.local).unwrap().count(), 0);
        }
    }
    #[test]
    fn windows_helper_host_unit_missing_permit_and_changed_policy_refuse_before_dispatch() {
        let f = Fixture::new();
        let stage = f.stage().unwrap();
        let operation = Operation::Write {
            path: f._dir.path().join("project").join("must-not-exist.txt"),
            content: "BAD".into(),
        };
        let policy = SandboxPolicy::new(
            SandboxMode::WorkspaceWrite,
            &[f._dir.path().join("project")],
        )
        .unwrap();
        assert!(
            matches!(stage.run(&policy, None, operation.clone(), ||false, ||true), Err(SandboxError::NotEnforced(message)) if message.contains("execution permit"))
        );
        let policy = SandboxPolicy::new(SandboxMode::FullAccess, &[]).unwrap();
        assert!(
            matches!(stage.run(&policy, None, operation, ||false, ||true), Err(SandboxError::NotEnforced(message)) if message.contains("policy changed"))
        );
        assert!(
            !f._dir
                .path()
                .join("project")
                .join("must-not-exist.txt")
                .exists()
        );
    }
    #[test]
    #[ignore = "Explicit frozen U5 helper runner with a normal primary token outside Codex"]
    fn windows_helper_host_live_full_staging_roundtrip() {
        windows::host_preflight().unwrap();
        let _token = helper::HelperToken::current(true).expect("normal primary token required");
        let f = Fixture::new();
        let binary = PathBuf::from(
            std::env::var_os("POLARIS_WINDOWS_HELPER_BINARY").expect("frozen real helper required"),
        );
        let stage = StagedHelper::stage_at(
            f.entry.clone(),
            &binary,
            &f.local,
            f.project.clone(),
            SandboxMode::FullAccess,
        )
        .unwrap();
        let policy = SandboxPolicy::new(SandboxMode::FullAccess, &[]).unwrap();
        let path = f._dir.path().join("project").join("source.txt");
        let invoke = |operation| {
            let start = std::time::Instant::now();
            let result = stage
                .run(
                    &policy,
                    None,
                    operation,
                    || start.elapsed() > std::time::Duration::from_secs(15),
                    || true,
                )
                .unwrap();
            assert!(
                result.control.pending.is_none() && result.control.problem.is_none(),
                "{:?}",
                result.control
            );
            assert_eq!(result.control.end, ControlledEnd::Exited);
            assert!(result.control.status.is_some_and(|status| status.success()));
            result.reply.unwrap()
        };
        assert!(matches!(
            invoke(Operation::Write {
                path: path.clone(),
                content: "日本語\n".into()
            }),
            Outcome::Text(_)
        ));
        assert!(
            matches!(invoke(Operation::Read {path:path.clone(),offset:0,limit:10}),Outcome::Text(value) if value.contains("日本語"))
        );
        assert!(matches!(
            invoke(Operation::Edit {
                path: path.clone(),
                old: "日本語".into(),
                new: "変更".into()
            }),
            Outcome::Text(_)
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "変更\n");
        assert!(matches!(
            invoke(Operation::Edit {
                path: path.clone(),
                old: "absent".into(),
                new: "BAD".into()
            }),
            Outcome::RequestError(_)
        ));
        let outside = f._dir.path().join("explicit-full-outside.txt");
        assert!(matches!(
            invoke(Operation::Write {
                path: outside.clone(),
                content: "explicit full".into()
            }),
            Outcome::Text(_)
        ));
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "explicit full");
        stage.verify().unwrap();
        println!("HELPER_HOST_FULL_OK=5");
    }
}
