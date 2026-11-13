//! Process-lifetime Windows legacy admission; V2 migration remains refused.
pub use polaris_tools::entry_kernel::WindowsEntryError;
use polaris_tools::entry_kernel::WindowsLegacyEntryKernel;
use std::sync::OnceLock;

pub struct WindowsProductionEntryLease {
    kernel: WindowsLegacyEntryKernel,
}

impl WindowsProductionEntryLease {
    pub fn enter_current() -> Result<Self, WindowsEntryError> {
        Ok(Self {
            kernel: WindowsLegacyEntryKernel::enter_current()?,
        })
    }

    pub fn verify(&self) -> Result<(), WindowsEntryError> {
        self.kernel.verify()
    }

    pub fn is_legacy(&self) -> bool {
        true
    }
}

// Every host operation must share this admission, never substitute a caller's
// path or environment home. OS process teardown closes these retained handles.
static CURRENT_ENTRY: OnceLock<WindowsProductionEntryLease> = OnceLock::new();

pub fn install_current_entry() -> Result<&'static WindowsProductionEntryLease, WindowsEntryError> {
    if CURRENT_ENTRY.get().is_none() {
        let lease = WindowsProductionEntryLease::enter_current()?;
        let _ = CURRENT_ENTRY.set(lease);
    }
    let lease = CURRENT_ENTRY.get().ok_or(WindowsEntryError::Storage)?;
    lease.verify()?;
    Ok(lease)
}

pub fn verify_current_entry() -> Result<(), WindowsEntryError> {
    CURRENT_ENTRY
        .get()
        .ok_or(WindowsEntryError::Identity)?
        .verify()
}
