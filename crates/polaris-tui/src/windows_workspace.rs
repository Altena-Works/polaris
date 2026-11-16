//! Windows session writes use the existing project lease, not file rewind.
use polaris_core::project_mutation::{
    ProjectMutationError, ProjectMutationLeaseV1, ProjectMutationOwnerV1,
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
}
