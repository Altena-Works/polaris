//! Current process admission is shared with every normal Windows host entry.
use polaris_auth::protection::WindowsPinnedDirectory;
use polaris_sandbox::{SandboxError, SandboxMode};
use polaris_tools::windows_helper_host::StagedHelper;
use std::sync::Arc;

pub fn prepare_current(
    root: WindowsPinnedDirectory,
    mode: SandboxMode,
) -> Result<Arc<StagedHelper>, SandboxError> {
    let entry = polaris_mcp::entry_gate::retained_current_kernel().map_err(|_| {
        SandboxError::NotEnforced("Current Windows host entry is unavailable".into())
    })?;
    StagedHelper::prepare_current(entry, root, mode)
}
