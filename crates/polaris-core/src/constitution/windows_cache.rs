//! Fixed-home private cache publication; cache paths are never write authority.
use super::{
    windows_io::{Source, denied, error, plain, spelling},
    wrap::{FILE_NAME, MAX_BYTES},
};
use polaris_auth::{
    AuthError,
    protection::{ProtectedPathsSnapshot, WindowsFamilyDirectory, WindowsPinnedDirectory},
};
use std::{
    ffi::OsStr,
    io::{self, Read, Write},
    path::Path,
};

fn qualified(family: &WindowsFamilyDirectory, path: &Path) -> io::Result<()> {
    let pin = WindowsPinnedDirectory::open_existing(path).map_err(error)?;
    spelling(&pin, path)?;
    if pin.identity() != family.identity() {
        return Err(denied());
    }
    family.revalidate().map_err(error)
}

fn parent(home: &Path, path: &Path, create: bool) -> io::Result<WindowsFamilyDirectory> {
    let root = plain(home)?.join(".polaris");
    let path = plain(path)?;
    let relative = path.strip_prefix(&root).map_err(|_| denied())?;
    let parts: Vec<_> = relative.iter().collect();
    if parts.last().is_none_or(|name| {
        *name != OsStr::new(FILE_NAME) && *name != OsStr::new("agentsmd-wrap.failed")
    }) {
        return Err(denied());
    }
    if parts.len() != 1
        && (parts.len() != 4
            || parts[0] != "state"
            || parts[1] != "wraps"
            || !parts[2].to_str().is_some_and(|key| {
                key.len() == 16
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            }))
    {
        return Err(denied());
    }
    let mut current = WindowsFamilyDirectory::open_existing(&root).map_err(error)?;
    let mut prefix = root;
    qualified(&current, &prefix)?;
    for name in &parts[..parts.len() - 1] {
        current = match current.child(name, false) {
            Ok(child) => child,
            Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound && create => {
                let child = match current.child(name, true) {
                    Ok(child) => child,
                    Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
                        current.child(name, false).map_err(error)?
                    }
                    Err(e) => return Err(error(e)),
                };
                child.sync_all().map_err(error)?;
                current.sync_all().map_err(error)?;
                child
            }
            Err(e) => return Err(error(e)),
        };
        prefix.push(name);
        qualified(&current, &prefix)?;
    }
    current.revalidate().map_err(error)?;
    Ok(current)
}

pub(super) fn read(path: &Path) -> io::Result<String> {
    let home = polaris_auth::protection::trusted_home().map_err(error)?;
    polaris_auth::protection::with_protected_paths(|p| read_at(&home, path, p)).map_err(error)?
}
fn read_at(home: &Path, path: &Path, protection: &ProtectedPathsSnapshot) -> io::Result<String> {
    let family = parent(home, path, false)?;
    // Only a leaf the private family admits (owner-only security, one link,
    // same identity) is read, as the writer requires. The family handle does
    // not share delete, so the name cannot be replaced while the body is read
    // through it; the version must still match before the bytes return.
    let leaf = family
        .open_file(path.file_name().ok_or_else(denied)?, false, false)
        .map_err(error)?;
    let before = leaf.version()?;
    let observed = Source::new(path)?.read(protection, MAX_BYTES as usize)?;
    observed.verify()?;
    if leaf.version()? != before || before.1 != observed.body.len() as u64 {
        return Err(denied());
    }
    family.revalidate().map_err(error)?;
    Ok(observed.body)
}

pub(super) fn write(path: &Path, text: &str) -> io::Result<()> {
    let home = polaris_auth::protection::trusted_home().map_err(error)?;
    polaris_auth::protection::with_protected_paths(|p| write_at(&home, path, text, p))
        .map_err(error)?
}
fn write_at(
    home: &Path,
    path: &Path,
    text: &str,
    protection: &ProtectedPathsSnapshot,
) -> io::Result<()> {
    if text.len() > MAX_BYTES as usize || protection.windows_contains_path(path).map_err(error)? {
        return Err(denied());
    }
    let family = parent(home, path, true)?;
    let target = path.file_name().ok_or_else(denied)?;
    let old = match family.open_mutable_file(target) {
        Ok(file) => Some(file),
        Err(AuthError::Io(e)) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(error(e)),
    };
    let before = old.as_ref().map(|f| f.version()).transpose()?;
    if before
        .as_ref()
        .is_some_and(|v| protection.windows_identities().contains(&v.0))
    {
        return Err(denied());
    }
    let temporary = format!(".agentsmd-wrap.{}.tmp", super::reference::nonce()?);
    let mut file = family
        .open_file(OsStr::new(&temporary), true, true)
        .map_err(error)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    let expected = file.version()?;
    drop(file);
    if old.as_ref().map(|f| f.version()).transpose()? != before {
        return Err(denied());
    }
    family
        .replace_exact_version(OsStr::new(&temporary), target, expected)
        .map_err(error)?;
    drop(old);
    family.sync_all().map_err(error)?;
    let mut published = family.open_file(target, false, false).map_err(error)?;
    let version = published.version()?;
    if version.0 != expected.0 || version.1 != text.len() as u64 {
        return Err(denied());
    }
    let mut bytes = Vec::new();
    (&mut published)
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes != text.as_bytes() || published.version()? != version {
        return Err(denied());
    }
    family.revalidate().map_err(error)
}

#[cfg(test)]
#[path = "windows_cache_tests.rs"]
mod tests;
