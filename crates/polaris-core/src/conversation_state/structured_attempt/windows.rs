//! Native I/O only; source/turn/receipt validation stays in the shared owner.
use super::*;
use polaris_auth::{AuthError, protection::WindowsFamilyDirectory};
use std::{ffi::OsStr, io::Read};

impl ConversationStore {
    fn attempt_directory(
        &self,
        epoch: u64,
        create: bool,
    ) -> io::Result<Option<std::sync::Arc<WindowsFamilyDirectory>>> {
        let native = self.windows()?;
        native.admit_supported()?;
        let mut parent = native.directory.clone();
        for name in ["structured-attempts".to_string(), epoch.to_string()] {
            let child = match parent.child(OsStr::new(&name), false) {
                Ok(child) => child,
                Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound && create => {
                    let child = WindowsConversationStore::child(&parent, &name)?;
                    child.sync_all().map_err(windows_error)?;
                    parent.sync_all().map_err(windows_error)?;
                    child
                }
                Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                    parent.revalidate().map_err(windows_error)?;
                    native.verify()?;
                    return Ok(None);
                }
                Err(e) => return Err(windows_error(e)),
            };
            parent = std::sync::Arc::new(child);
        }
        native.verify()?;
        Ok(Some(parent))
    }
    pub(crate) fn read_structured_attempt(
        &self,
        epoch: u64,
        turn: u64,
    ) -> io::Result<Option<StructuredAttemptReceipt>> {
        let Some(directory) = self.attempt_directory(epoch, false)? else {
            return Ok(None);
        };
        let name = format!("{turn}.json");
        let mut file = match directory.open_file(OsStr::new(&name), false, false) {
            Ok(file) => file,
            Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(windows_error(e)),
        };
        let version = file.version()?;
        if version.1 > MAX_RECEIPT_BYTES {
            return Err(invalid("Structured extraction record exceeds 1 MiB"));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_RECEIPT_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if file.version()? != version || bytes.len() as u64 != version.1 {
            return Err(invalid(
                "Structured extraction record changed while reading",
            ));
        }
        directory.revalidate().map_err(windows_error)?;
        self.windows()?.verify()?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }
}
impl LockedConversation<'_> {
    pub(super) fn write_structured_attempt(
        &self,
        receipt: &StructuredAttemptReceipt,
    ) -> io::Result<()> {
        let bytes = serde_json::to_vec(receipt)?;
        if bytes.len() as u64 > MAX_RECEIPT_BYTES {
            return Err(invalid("Structured extraction record exceeds 1 MiB"));
        }
        let directory = self
            .store
            .attempt_directory(receipt.epoch, true)?
            .ok_or_else(|| invalid("Missing structured extraction directory"))?;
        let name = format!("{}.json", receipt.turn);
        fail_point("structured_attempt_before_write")?;
        WindowsConversationStore::atomic_write_at(&directory, OsStr::new(&name), &bytes)?;
        let readback = self
            .store
            .read_structured_attempt(receipt.epoch, receipt.turn)?
            .ok_or_else(|| invalid("Missing structured extraction readback"))?;
        if serde_json::to_vec(&readback)? != bytes {
            return Err(invalid("Structured extraction readback mismatch"));
        }
        self.store.windows()?.verify()?;
        fail_point("structured_attempt_after_write")
    }
}
