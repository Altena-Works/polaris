//! Exact-prefix joined seals using retained native directories and files.
use super::super::windows_backend::{bytes, error};
use super::*;
use polaris_auth::protection::WindowsFamilyDirectory;
use std::{ffi::OsStr, sync::Arc};

type Directory = Arc<WindowsFamilyDirectory>;
type Result<T> = std::result::Result<T, ManagementEffectStoreError>;
fn names(parent: &Directory, maximum: usize) -> Result<Vec<String>> {
    parent
        .entries(maximum.min(65_536))
        .map_err(error)?
        .into_iter()
        .map(|entry| {
            entry
                .name
                .into_string()
                .map_err(|_| ManagementEffectStoreError::ForeignPrefix)
        })
        .collect()
}
fn directory(parent: &Directory, name: &str) -> Result<Option<Directory>> {
    match parent.child(OsStr::new(name), false) {
        Ok(child) => Ok(Some(Arc::new(child))),
        Err(polaris_auth::AuthError::Io(io)) if io.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(value) => Err(error(value)),
    }
}
fn optional(parent: &Directory, name: &str, maximum: u64) -> Result<Option<Vec<u8>>> {
    let file = if name == CURRENT {
        parent.open_mutable_file(OsStr::new(name))
    } else {
        parent.open_file(OsStr::new(name), false, false)
    };
    match file {
        Ok(file) => bytes(&file, maximum).map(Some),
        Err(polaris_auth::AuthError::Io(io)) if io.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(value) => Err(error(value)),
    }
}
fn validate(parent: &Directory, payloads: &[(&str, &[u8], u64); 4], complete: bool) -> Result<()> {
    let observed = names(parent, 4)?;
    for name in &observed {
        if !payloads.iter().any(|(expected, _, _)| *expected == name) {
            return Err(ManagementEffectStoreError::ForeignPrefix);
        }
    }
    for (name, expected, maximum) in payloads {
        match optional(parent, name, *maximum)? {
            Some(body) if expected.starts_with(&body) && (!complete || body == *expected) => {}
            None if !complete => {}
            _ => return Err(ManagementEffectStoreError::ForeignPrefix),
        }
    }
    Ok(())
}
fn resume(parent: &Directory, name: &str, expected: &[u8], maximum: u64) -> Result<()> {
    joined_payload_bound("native joined prefix", expected, maximum)?;
    let before = optional(parent, name, maximum)?;
    if before
        .as_ref()
        .is_some_and(|body| !expected.starts_with(body))
    {
        return Err(ManagementEffectStoreError::ForeignPrefix);
    }
    let mut file = parent
        .open_file(OsStr::new(name), true, before.is_none())
        .map_err(error)?;
    if bytes(&file, maximum)? != before.clone().unwrap_or_default() {
        return Err(ManagementEffectStoreError::ForeignPrefix);
    }
    file.seek(SeekFrom::End(0))?;
    file.write_all(&expected[before.as_ref().map_or(0, Vec::len)..])?;
    file.sync_all()?;
    if bytes(&file, maximum)? != expected {
        return Err(ManagementEffectStoreError::ForeignPrefix);
    }
    parent.sync_all().map_err(error)
}
impl ManagementEffectStoreV1 {
    pub(in crate::management_effect::store) fn seal_generation_joined(
        &self,
        lease: &ProjectMutationLeaseV1,
        root: &Directory,
        state: &JournalStateV1,
    ) -> Result<()> {
        self.check_lease(lease)?;
        let named = WindowsFamilyDirectory::open_existing(&self.root).map_err(error)?;
        if named.identity() != root.identity() {
            return Err(ManagementEffectStoreError::InvalidStore);
        }
        let artifacts = joined_seal_payloads(state)?;
        let next = artifacts.next;
        let payloads = artifacts.payloads();
        let pointer = &artifacts.pointer_bytes;
        let stage_name = format!(".seal-{next}.v1.tmp");
        let pointer_name = format!(".CURRENT-{next}.v1.tmp");
        let final_name = next.to_string();
        for name in names(root, self.limits.max_records)? {
            if ![
                OWNER_LOCK_NAME,
                JOURNAL_NAME,
                CURRENT,
                GENERATIONS,
                &pointer_name,
            ]
            .contains(&name.as_str())
            {
                return Err(ManagementEffectStoreError::ForeignPrefix);
            }
        }
        let current = optional(root, CURRENT, MAX_POINTER_BYTES)?;
        let published = current.as_deref() == Some(pointer.as_slice());
        if !published && self.load()?.cursor() != state.cursor() {
            return Err(ManagementEffectStoreError::StaleCursor);
        }
        if let Some(body) = optional(root, &pointer_name, MAX_POINTER_BYTES)?
            && (published || !pointer.starts_with(&body))
        {
            return Err(ManagementEffectStoreError::ForeignPrefix);
        }
        let generations = directory(root, GENERATIONS)?;
        let mut stage = None;
        let mut final_directory = None;
        if let Some(generations) = &generations {
            for name in names(generations, self.limits.max_records)? {
                let prior = name
                    .parse::<u64>()
                    .ok()
                    .is_some_and(|n| n > 0 && n <= state.generation && n.to_string() == name);
                if !prior && name != stage_name && name != final_name {
                    return Err(ManagementEffectStoreError::ForeignPrefix);
                }
            }
            stage = directory(generations, &stage_name)?;
            final_directory = directory(generations, &final_name)?;
            if stage.is_some() && final_directory.is_some() {
                return Err(ManagementEffectStoreError::ForeignPrefix);
            }
            if let Some(stage) = &stage {
                validate(stage, &payloads, false)?;
            }
            if let Some(final_directory) = &final_directory {
                validate(final_directory, &payloads, true)?;
            }
        }
        if published {
            if stage.is_some() || final_directory.is_none() {
                return Err(ManagementEffectStoreError::ForeignPrefix);
            }
            return Ok(());
        }
        self.check_lease(lease)?;
        let generations = match generations {
            Some(value) => value,
            None => Arc::new(root.child(OsStr::new(GENERATIONS), true).map_err(error)?),
        };
        if final_directory.is_none() {
            let stage = match stage {
                Some(value) => value,
                None => Arc::new(
                    generations
                        .child(OsStr::new(&stage_name), true)
                        .map_err(error)?,
                ),
            };
            #[cfg(test)]
            seal_fault(1)?;
            for (name, expected, max) in payloads {
                self.check_lease(lease)?;
                resume(&stage, name, expected, max)?;
                #[cfg(test)]
                seal_fault(match name {
                    ARCHIVE => 2,
                    CHECKPOINT => 3,
                    MANIFEST => 4,
                    JOURNAL_NAME => 5,
                    _ => unreachable!(),
                })?;
            }
            stage.sync_all().map_err(error)?;
            // Drop the retained source before opening the native DELETE lease.
            drop(stage);
            generations
                .rename_child_no_clobber(OsStr::new(&stage_name), OsStr::new(&final_name))
                .map_err(error)?;
            generations.sync_all().map_err(error)?;
        }
        let final_directory = directory(&generations, &final_name)?
            .ok_or(ManagementEffectStoreError::ForeignPrefix)?;
        validate(&final_directory, &payloads, true)?;
        #[cfg(test)]
        seal_fault(6)?;
        self.check_lease(lease)?;
        resume(root, &pointer_name, pointer, MAX_POINTER_BYTES)?;
        root.sync_all().map_err(error)?;
        #[cfg(test)]
        seal_fault(7)?;
        if optional(root, CURRENT, MAX_POINTER_BYTES)? != current
            || optional(root, &pointer_name, MAX_POINTER_BYTES)?.as_deref()
                != Some(pointer.as_slice())
        {
            return Err(ManagementEffectStoreError::ForeignPrefix);
        }
        root.replace(OsStr::new(&pointer_name), OsStr::new(CURRENT))
            .map_err(error)?;
        #[cfg(test)]
        seal_fault(8)?;
        root.sync_all().map_err(error)?;
        #[cfg(test)]
        seal_fault(9)?;
        if optional(root, CURRENT, MAX_POINTER_BYTES)?.as_deref() != Some(pointer.as_slice())
            || self.active_generation()?.number != next
        {
            return Err(ManagementEffectStoreError::CorruptJournal);
        }
        Ok(())
    }
}
