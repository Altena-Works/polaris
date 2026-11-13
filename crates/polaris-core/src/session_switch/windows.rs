//! Native private capabilities for the existing session-switch protocol.
use super::*;
use polaris_auth::{AuthError, protection::WindowsFamilyDirectory};
use std::{
    ffi::OsStr,
    io::{Read, Write},
    path::PathBuf,
};

fn error(error: AuthError) -> io::Error {
    match error {
        AuthError::Io(error) => error,
        _ => io::Error::other("Unqualified conversation switch storage"),
    }
}
fn directory(path: &Path) -> io::Result<WindowsFamilyDirectory> {
    crate::windows_fs::verify_store_entry(path)?;
    WindowsFamilyDirectory::open_existing(path).map_err(error)
}
fn ensure(parent: &WindowsFamilyDirectory, name: &str) -> io::Result<WindowsFamilyDirectory> {
    match parent.child(OsStr::new(name), true) {
        Ok(child) => {
            child.sync_all().map_err(error)?;
            parent.sync_all().map_err(error)?;
            Ok(child)
        }
        Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
            parent.child(OsStr::new(name), false).map_err(error)
        }
        Err(e) => Err(error(e)),
    }
}
fn named_child_root(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let pin = directory(parent)?;
    ensure(&pin, name)?.revalidate().map_err(error)?;
    Ok(parent.join(name))
}
pub(super) fn family_root(state: &Path) -> io::Result<PathBuf> {
    named_child_root(state, "tui-admissions-v1")
}
pub(super) fn ensure_orphan_root(data: &Path) -> io::Result<PathBuf> {
    named_child_root(data, "session-switch-orphans-v1")
}
pub(super) fn existing_family_root(state: &Path) -> io::Result<Option<PathBuf>> {
    let pin = directory(state)?;
    match pin.child(OsStr::new("tui-admissions-v1"), false) {
        Ok(_) => Ok(Some(state.join("tui-admissions-v1"))),
        Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(error(e)),
    }
}
pub(super) fn write_descriptor(state: &Path, descriptor: &SwitchDescriptor) -> io::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(descriptor)?;
    if bytes.len() > 16 * 1024 {
        return Err(io::Error::other(
            "Conversation switch record exceeds the limit",
        ));
    }
    let parent = directory(state)?;
    let root = ensure(&parent, "session-switches-v1")?;
    let mut file = root
        .open_file(
            OsStr::new(&format!("{}.json", descriptor.operation_id.as_hex())),
            true,
            true,
        )
        .map_err(error)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    root.sync_all().map_err(error)?;
    Ok(bytes)
}
pub(super) fn read_descriptor_bytes(
    state: &Path,
    id: ManagementOperationIdV1,
) -> io::Result<Vec<u8>> {
    let parent = directory(state)?;
    let root = parent
        .child(OsStr::new("session-switches-v1"), false)
        .map_err(error)?;
    let mut file = root
        .open_file(OsStr::new(&format!("{}.json", id.as_hex())), false, false)
        .map_err(error)?;
    if file.metadata()?.len() > 16 * 1024 {
        return Err(io::Error::other(
            "Invalid conversation switch record format",
        ));
    }
    let before = file.version()?;
    let mut bytes = Vec::new();
    (&mut file).take(16 * 1024 + 1).read_to_end(&mut bytes)?;
    if file.version()? != before {
        return Err(io::Error::other("Conversation switch record changed"));
    }
    Ok(bytes)
}
pub(super) fn is_partial_child(path: &Path, descriptor: &SwitchDescriptor) -> io::Result<bool> {
    let child = directory(path)?;
    let mut file = match child.open_file(OsStr::new("state.json"), false, false) {
        Ok(file) => file,
        Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(error(e)),
    };
    let before = file.version()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if file.version()? != before || bytes.len() as u64 != before.1 {
        return Err(io::Error::other("Fork destination marker changed"));
    }
    let state: crate::conversation_state::ConversationStateV2 = serde_json::from_slice(&bytes)?;
    if state.generation == 0
        && let Some(expected) = descriptor.initial_state_hash
    {
        return Ok(state_hash(&state)? == expected);
    }
    Ok(false)
}
pub(super) fn private_child_exists(parent: &Path, child: &Path) -> io::Result<bool> {
    if child.parent() != Some(parent) {
        return Err(io::Error::other("Conversation child is outside its parent"));
    }
    crate::windows_fs::verify_store_entry(parent.parent().unwrap_or(parent))?;
    let parent = match WindowsFamilyDirectory::open_existing(parent) {
        Ok(parent) => parent,
        Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(error(e)),
    };
    match parent.child(
        child
            .file_name()
            .ok_or_else(|| io::Error::other("Missing child name"))?,
        false,
    ) {
        Ok(_) => Ok(true),
        Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(error(e)),
    }
}
pub(super) fn sync_directory(path: &Path) -> io::Result<()> {
    directory(path)?.sync_all().map_err(error)
}
pub(super) fn quarantine_child(
    sessions: &Path,
    child: &Path,
    orphans: &Path,
    target: &Path,
) -> io::Result<()> {
    if child.parent() != Some(sessions) || target.parent() != Some(orphans) {
        return Err(io::Error::other("Conversation archive parent mismatch"));
    }
    let source = directory(sessions)?;
    let destination = directory(orphans)?;
    source
        .move_child_no_clobber(
            child
                .file_name()
                .ok_or_else(|| io::Error::other("Missing source name"))?,
            &destination,
            target
                .file_name()
                .ok_or_else(|| io::Error::other("Missing archive name"))?,
        )
        .map_err(error)
}
pub(super) fn validate_orphan_candidate(path: &Path) -> io::Result<()> {
    hash_orphan_tree(path, &mut Sha256::new(), &mut 0, 0)
}
pub(super) fn hash_orphan_tree(
    path: &Path,
    hasher: &mut Sha256,
    entries: &mut usize,
    depth: usize,
) -> io::Result<()> {
    fn walk(
        dir: &WindowsFamilyDirectory,
        hasher: &mut Sha256,
        entries: &mut usize,
        depth: usize,
    ) -> io::Result<()> {
        if depth > 8 {
            return Err(io::Error::other(
                "Archived conversation depth exceeds the limit",
            ));
        }
        let mut children = dir.entries(4096).map_err(error)?;
        children.sort_by(|a, b| a.name.cmp(&b.name));
        let names: Vec<_> = children
            .iter()
            .map(|e| {
                (
                    e.name.clone(),
                    e.child.as_ref().map(WindowsFamilyDirectory::identity),
                )
            })
            .collect();
        let mut pins = Vec::new();
        for child in &children {
            *entries += 1;
            if *entries > 4096 {
                return Err(io::Error::other(
                    "Archived conversation file count exceeds the limit",
                ));
            }
            let bytes = child.name.as_encoded_bytes();
            hasher.update((bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
            if let Some(child) = &child.child {
                hasher.update(b"directory");
                walk(child, hasher, entries, depth + 1)?;
            } else {
                let mut file = dir.open_file(&child.name, false, false).map_err(error)?;
                let before = file.version()?;
                hasher.update(b"file");
                hasher.update(file.metadata()?.len().to_le_bytes());
                let mut buffer = [0; 64 * 1024];
                loop {
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&buffer[..read]);
                }
                file.sync_all()?;
                pins.push((file, before));
            }
        }
        let mut fresh = dir.entries(4096).map_err(error)?;
        fresh.sort_by(|a, b| a.name.cmp(&b.name));
        let fresh: Vec<_> = fresh
            .iter()
            .map(|e| {
                (
                    e.name.clone(),
                    e.child.as_ref().map(WindowsFamilyDirectory::identity),
                )
            })
            .collect();
        if fresh != names {
            return Err(io::Error::other("Archived conversation tree changed"));
        }
        for (file, before) in pins {
            if file.version()? != before {
                return Err(io::Error::other("Archived conversation file changed"));
            }
        }
        dir.sync_all().map_err(error)
    }
    walk(&directory(path)?, hasher, entries, depth)
}
