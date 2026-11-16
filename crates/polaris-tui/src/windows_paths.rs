//! Native Windows path spelling checks shared by saves and session readers.
use polaris_auth::protection::validate_windows_absolute_path;
use std::path::{Path, PathBuf};
use windows_sys::Win32::{
    Foundation::HANDLE,
    Globalization::{CSTR_EQUAL, CompareStringOrdinal},
    Storage::FileSystem::GetFinalPathNameByHandleW,
};
fn error() -> String {
    std::io::Error::last_os_error().to_string()
}
pub(crate) fn plain_path(path: &Path) -> Result<PathBuf, String> {
    let text = path.to_str().ok_or("Invalid destination path")?;
    let path = PathBuf::from(text.strip_prefix(r"\\?\").unwrap_or(text));
    validate_windows_absolute_path(&path)
        .map_err(|_| "The destination must be an unaliased absolute drive path".to_owned())?;
    Ok(path)
}
pub(crate) fn same(left: &[u16], right: &[u16]) -> bool {
    let (Ok(a), Ok(b)) = (i32::try_from(left.len()), i32::try_from(right.len())) else {
        return false;
    };
    !left.is_empty()
        && !right.is_empty()
        && unsafe { CompareStringOrdinal(left.as_ptr(), a, right.as_ptr(), b, 1) } == CSTR_EQUAL
}
pub(crate) fn final_path(handle: HANDLE, volume: u32) -> Result<Vec<u16>, String> {
    let mut name = vec![0u16; 32768];
    let length =
        unsafe { GetFinalPathNameByHandleW(handle, name.as_mut_ptr(), name.len() as u32, volume) };
    if length == 0 {
        return Err(error());
    }
    if length as usize >= name.len() {
        return Err("The destination path is too long".into());
    }
    name.truncate(length as usize);
    Ok(name)
}
