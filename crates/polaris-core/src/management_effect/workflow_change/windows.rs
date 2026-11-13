//! Native capabilities for the unchanged local workflow descriptor protocol.
use super::*;
use crate::project_mutation::ProjectReadLeaseV1;
use polaris_auth::{AuthError, protection::WindowsFamilyDirectory};
use std::{
    ffi::OsStr,
    io::{Read, Write},
};

fn error(error: AuthError) -> WorkflowChangeError {
    match error {
        AuthError::Io(error) => error.into(),
        _ => WorkflowChangeError::DescriptorMismatch,
    }
}
pub(super) fn validate_binding(owner: &WorkflowChangeOwner<'_>) -> Result<(), WorkflowChangeError> {
    crate::windows_fs::verify_store_entry(owner.state_dir)?;
    ProjectReadLeaseV1::Mutation(owner.lease)
        .verify(owner.state_dir)
        .map_err(|_| WorkflowChangeError::DescriptorMismatch)?;
    let state = WindowsFamilyDirectory::open_existing(owner.state_dir).map_err(error)?;
    if state.identity() != owner.effects.windows_state_identity()? {
        return Err(WorkflowChangeError::DescriptorMismatch);
    }
    state.revalidate().map_err(error)
}
pub(super) fn validate_session(
    owner: &WorkflowChangeOwner<'_>,
    session: &PersistedSession,
    snapshot: &ConversationSnapshot,
) -> Result<(), WorkflowChangeError> {
    owner
        .lease
        .verify_windows_project(Path::new(&snapshot.state.project_id))
        .map_err(|_| WorkflowChangeError::DescriptorMismatch)?;
    let project = std::fs::canonicalize(&snapshot.state.project_id)?;
    if owner.effects.project_scope_hash()
        != ManagementEffectHashV1::digest(project.as_os_str().as_encoded_bytes())
        || !crate::windows_fs::session_root_matches(
            &session.data_root,
            session.store.directory(),
            &snapshot.state.session_id,
        )?
    {
        return Err(WorkflowChangeError::DescriptorMismatch);
    }
    Ok(())
}
fn root(
    state: &Path,
    lease: &ProjectMutationLeaseV1,
    create: bool,
) -> Result<WindowsFamilyDirectory, WorkflowChangeError> {
    crate::windows_fs::verify_store_entry(state)?;
    ProjectReadLeaseV1::Mutation(lease)
        .verify(state)
        .map_err(|_| WorkflowChangeError::DescriptorMismatch)?;
    let parent = WindowsFamilyDirectory::open_existing(state).map_err(error)?;
    match parent.child(OsStr::new(DIRECTORY), false) {
        Ok(root) => Ok(root),
        Err(AuthError::Io(e)) if create && e.kind() == io::ErrorKind::NotFound => {
            let child = match parent.child(OsStr::new(DIRECTORY), true) {
                Ok(child) => child,
                Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
                    parent.child(OsStr::new(DIRECTORY), false).map_err(error)?
                }
                Err(e) => return Err(error(e)),
            };
            child.sync_all().map_err(error)?;
            parent.sync_all().map_err(error)?;
            Ok(child)
        }
        Err(e) => Err(error(e)),
    }
}
fn inventory(root: &WindowsFamilyDirectory) -> Result<Vec<(String, u64)>, WorkflowChangeError> {
    let mut result = Vec::new();
    for entry in root.entries(MAX_DESCRIPTORS).map_err(error)? {
        if entry.child.is_some() {
            return Err(WorkflowChangeError::DescriptorMismatch);
        }
        let name = entry
            .name
            .into_string()
            .map_err(|_| WorkflowChangeError::DescriptorMismatch)?;
        let file = root
            .open_file(OsStr::new(&name), false, false)
            .map_err(error)?;
        result.push((name, file.metadata()?.len()));
    }
    Ok(result)
}
fn capacity(
    root: &WindowsFamilyDirectory,
    effects: &ManagementEffectStoreV1,
    incoming: usize,
) -> Result<(), WorkflowChangeError> {
    // Qualify the entire retained inventory before any terminal-only cleanup.
    for (name, _) in inventory(root)? {
        let Some(id) = name
            .strip_suffix(".json")
            .and_then(|s| s.parse::<ManagementOperationIdV1>().ok())
        else {
            continue;
        };
        if effects.effect(id)?.is_some_and(|e| e.state.is_terminal()) {
            root.unlink_file(OsStr::new(&name)).map_err(error)?;
        }
    }
    root.sync_all().map_err(error)?;
    let items = inventory(root)?;
    let mut total = 0u64;
    for (_, size) in &items {
        total = total
            .checked_add(*size)
            .ok_or_else(|| io::Error::other("descriptor size overflow"))?;
    }
    if items.len() >= MAX_DESCRIPTORS
        || total
            .checked_add(incoming as u64)
            .is_none_or(|n| n > MAX_DESCRIPTOR_TOTAL_BYTES)
    {
        return Err(io::Error::other("workflow descriptor capacity exhausted").into());
    }
    Ok(())
}
pub(super) fn write_descriptor(
    state: &Path,
    lease: &ProjectMutationLeaseV1,
    descriptor: &WorkflowDescriptorV1,
    effects: &ManagementEffectStoreV1,
) -> Result<(), WorkflowChangeError> {
    let bytes = descriptor_bytes(descriptor)?;
    let root = root(state, lease, true)?;
    capacity(&root, effects, bytes.len())?;
    let name = format!("{}.json", descriptor.operation_id.as_hex());
    let mut file = root
        .open_file(OsStr::new(&name), true, true)
        .map_err(error)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    root.sync_all().map_err(error)
}
pub(super) fn read_descriptor_bytes(
    state: &Path,
    lease: &ProjectMutationLeaseV1,
    id: ManagementOperationIdV1,
) -> Result<Vec<u8>, WorkflowChangeError> {
    let root = root(state, lease, false)?;
    let mut file = root
        .open_file(OsStr::new(&format!("{}.json", id.as_hex())), false, false)
        .map_err(error)?;
    let before = file.version()?;
    if before.1 > MAX_DESCRIPTOR_BYTES as u64 {
        return Err(WorkflowChangeError::DescriptorMismatch);
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take((MAX_DESCRIPTOR_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if file.version()? != before || bytes.len() as u64 != before.1 {
        return Err(WorkflowChangeError::DescriptorMismatch);
    }
    Ok(bytes)
}
pub(super) fn remove_descriptor(
    state: &Path,
    lease: &ProjectMutationLeaseV1,
    id: ManagementOperationIdV1,
) -> Result<(), WorkflowChangeError> {
    let root = match root(state, lease, false) {
        Ok(root) => root,
        Err(WorkflowChangeError::Session(e)) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    match root.unlink_file(OsStr::new(&format!("{}.json", id.as_hex()))) {
        Ok(()) => root.sync_all().map_err(error),
        Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(error(e)),
    }
}
