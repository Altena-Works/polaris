//! Fixed, descriptor-relative infrastructure for the account registry.

#[cfg(not(windows))]
pub mod directory;
#[cfg(windows)]
#[path = "directory/windows.rs"]
pub mod directory;
pub mod observation;
pub mod owner;
pub mod store;
