//! Windows CLI session recovery and execution leases. File rewind stays closed.
use polaris_core::{
    management_effect::{ManagementEffectStoreV1, startup::WindowsManagementStartupV1},
    project_mutation::{ProjectActivityLeaseV1, ProjectMutationLeaseV1, ProjectMutationOwnerV1},
    sync::composite::C10CompositeBlockerV1,
};
use std::{io, path::Path, sync::Arc};

fn other(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn recover(
    project: &Path,
    state: &Path,
    lease: &ProjectMutationLeaseV1,
) -> io::Result<ManagementEffectStoreV1> {
    if lease.store_root() != state.join("rewind-workspace") {
        return Err(other("Project writer and session state directories differ"));
    }
    let startup = WindowsManagementStartupV1::recover(project, state, lease)?;
    if let Some(effect) = startup.blocker {
        return Err(other(format!(
            "Unresolved management operation {} ({}). New input cannot start{}",
            effect.request.operation_id,
            effect.request.inventory,
            startup
                .workflow_recovery_issue
                .map(|issue| format!(". Recovery reason: {issue}"))
                .unwrap_or_default()
        )));
    }
    Ok(startup.effects)
}

pub(super) fn with_management_lease<T>(
    cwd: &Path,
    state: &Path,
    data_root: &Path,
    project_id: &str,
    action: impl FnOnce(
        &ProjectMutationLeaseV1,
        &ManagementEffectStoreV1,
        &ProjectMutationOwnerV1,
    ) -> io::Result<T>,
) -> io::Result<T> {
    let project = polaris_core::project::resolve_root(cwd);
    if project.to_str() != Some(project_id)
        || data_root
            .join("state")
            .join(polaris_core::project::project_id(&project))
            != state
    {
        return Err(other("Project and session storage binding differ"));
    }
    let owner = ProjectMutationOwnerV1::for_project(&project).map_err(other)?;
    let lease = owner.try_mutation().map_err(other)?;
    let effects = recover(&project, state, &lease)?;
    action(&lease, &effects, &owner)
}

pub(super) fn begin_activity(
    cwd: &Path,
    state: &Path,
) -> io::Result<(ManagementEffectStoreV1, Arc<ProjectActivityLeaseV1>)> {
    let project = polaris_core::project::resolve_root(cwd);
    let owner = ProjectMutationOwnerV1::for_project(&project).map_err(other)?;
    let lease = owner.try_mutation().map_err(other)?;
    let effects = recover(&project, state, &lease)?;
    drop(lease);
    let activity = owner.try_activity().map_err(other)?;
    if C10CompositeBlockerV1::inspect_with_activity(&project, state, &activity)
        .map_err(other)?
        .is_some()
    {
        return Err(other("An unresolved management operation blocks CLI input"));
    }
    Ok((effects, Arc::new(activity)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_cli_owner_refuses_foreign_storage_before_creating_state() {
        let base = std::env::var_os("POLARIS_WINDOWS_STORAGE_TEST_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let fixture = tempfile::tempdir_in(base).unwrap();
        let project = polaris_core::project::resolve_root(fixture.path());
        let result: io::Result<()> = with_management_lease(
            fixture.path(),
            &fixture.path().join("foreign-state"),
            &fixture.path().join("data"),
            project.to_str().unwrap(),
            |_, _, _| panic!("A foreign storage binding cannot acquire management authority"),
        );
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("storage binding differ")
        );
        assert_eq!(std::fs::read_dir(fixture.path()).unwrap().count(), 0);
    }
}
