//! Windows local-session startup recovery under the actual project EX lease.
use super::{
    ManagementEffectSnapshotV1, ManagementEffectStoreV1, workflow_change::WorkflowChangeOwner,
};
use crate::{
    apply_intent::ApplyIntentIdleReadV1,
    project_mutation::{ProjectMutationLeaseV1, ProjectReadLeaseV1},
    session_switch::SessionSwitchOwner,
    sync::composite::C10CompositeBlockerV1,
};
use std::{io, path::Path};

pub struct WindowsManagementStartupV1 {
    pub effects: ManagementEffectStoreV1,
    pub workflow_recovery_issue: Option<String>,
    pub blocker: Option<ManagementEffectSnapshotV1>,
}
impl WindowsManagementStartupV1 {
    /// Checks retained file-apply/sync evidence before opening a writable
    /// management journal. Recovery never dispatches or republishes an apply.
    pub fn recover(
        project: &Path,
        state: &Path,
        lease: &ProjectMutationLeaseV1,
    ) -> io::Result<Self> {
        lease
            .verify_windows_project(project)
            .map_err(io::Error::other)?;
        let intent = ApplyIntentIdleReadV1::inspect(state, ProjectReadLeaseV1::Mutation(lease))
            .map_err(io::Error::other)?;
        intent.require_idle().map_err(io::Error::other)?;
        C10CompositeBlockerV1::inspect_with_mutation(project, state, lease)
            .map_err(io::Error::other)?;
        let project = project.canonicalize()?;
        let project_id = project
            .to_str()
            .ok_or_else(|| io::Error::other("Project path encoding"))?;
        let data_root = crate::project::storage_root_from_env()?;
        let database = state.join("memory.sqlite3");
        let effects = ManagementEffectStoreV1::open_at_state_dir(&project, state, lease)
            .map_err(io::Error::other)?;
        SessionSwitchOwner {
            effects: &effects,
            lease,
            state_dir: state,
        }
        .recover(&data_root, &database, project_id)
        .map_err(io::Error::other)?;
        let workflow_recovery_issue = WorkflowChangeOwner {
            effects: &effects,
            lease,
            state_dir: state,
        }
        .recover(&data_root, &database, project_id)
        .err()
        .map(|e| e.to_string());
        let blocker = C10CompositeBlockerV1::inspect_with_mutation(&project, state, lease)
            .map_err(io::Error::other)?;
        if workflow_recovery_issue.is_some() && blocker.is_none() {
            return Err(io::Error::other(
                "Workflow recovery issue without retained blocker",
            ));
        }
        intent.require_idle().map_err(io::Error::other)?;
        Ok(Self {
            effects,
            workflow_recovery_issue,
            blocker,
        })
    }
}
