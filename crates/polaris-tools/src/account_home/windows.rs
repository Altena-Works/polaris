//! Trusted OS account home lookup. Never consults or changes the environment.
use std::path::PathBuf;

pub use polaris_auth::protection::WindowsHomeError as TrustedHomeError;

/// The path is checked now, not a permanently pinned capability. Protected
/// consumers must retain their own no-follow directory and file handles.
pub fn trusted_user_home() -> Result<PathBuf, TrustedHomeError> {
    polaris_auth::protection::trusted_windows_user_home()
}
