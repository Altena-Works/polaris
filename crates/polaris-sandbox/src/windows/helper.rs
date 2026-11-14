//! OS attestations for the dedicated Windows helper. Wire context is metadata,
//! never approval: actual process token, pinned root and image must agree.
use super::profiles::{self, BoundProfile, ProfileBinding, ProfileMode};
use crate::SandboxMode;
use polaris_auth::protection::{WindowsFileIdentity, WindowsPinnedDirectory, WindowsPinnedFile};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_TOKEN, LocalFree},
    Security::*,
    System::Threading::{GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken},
};

#[cfg(test)]
pub(in crate::windows) mod live_tests;

fn invalid(message: &str) -> io::Error {
    io::Error::other(message.to_owned())
}
fn protected(error: polaris_auth::AuthError) -> io::Error {
    invalid(&error.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageIdentity {
    pub identity: WindowsFileIdentity,
    pub sha256: [u8; 32],
}
pub struct HelperImage {
    file: WindowsPinnedFile,
    proof: ImageIdentity,
    parent: WindowsPinnedDirectory,
    path: PathBuf,
}
impl HelperImage {
    pub fn inspect(path: &Path) -> io::Result<Self> {
        let parent = WindowsPinnedDirectory::open_existing(
            path.parent()
                .ok_or_else(|| invalid("Helper image has no parent"))?,
        )
        .map_err(protected)?;
        let file = parent
            .open_file(
                path.file_name()
                    .ok_or_else(|| invalid("Helper image has no basename"))?,
            )
            .map_err(protected)?;
        let bytes = file.read_bytes(256 * 1024 * 1024).map_err(protected)?;
        if bytes.is_empty() {
            return Err(invalid("Empty helper image"));
        }
        let proof = ImageIdentity {
            identity: file.identity(),
            sha256: Sha256::digest(&bytes).into(),
        };
        Ok(Self {
            file,
            proof,
            parent,
            path: path.to_owned(),
        })
    }
    pub fn proof(&self) -> ImageIdentity {
        self.proof.clone()
    }
    pub fn verify(&self) -> io::Result<()> {
        self.file.revalidate().map_err(protected)
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn stage_bytes(&self) -> io::Result<Vec<u8>> {
        let bytes = self.file.read_bytes(256 * 1024 * 1024).map_err(protected)?;
        if <[u8; 32]>::from(Sha256::digest(&bytes)) != self.proof.sha256 {
            return Err(invalid("Source helper hash changed"));
        }
        Ok(bytes)
    }
    pub fn verify_stage(&self, anchor: &WindowsPinnedDirectory) -> io::Result<()> {
        self.verify()?;
        super::grants::validate_stage_access(anchor, &self.parent, &self.file)
    }
}
pub fn canonical_directory(pin: &WindowsPinnedDirectory) -> io::Result<PathBuf> {
    profiles::canonical(pin).map(PathBuf::from)
}
pub fn directory_contains(root: &Path, path: &Path) -> bool {
    super::grants::path_contains(root, path)
}
pub fn operation_nonce() -> io::Result<String> {
    super::grants::operation_id()
}
pub fn trusted_local_app_data() -> io::Result<PathBuf> {
    let mut pointer = null_mut();
    let status = unsafe {
        windows_sys::Win32::UI::Shell::SHGetKnownFolderPath(
            &windows_sys::Win32::UI::Shell::FOLDERID_LocalAppData,
            0,
            null_mut(),
            &mut pointer,
        )
    };
    let result = (|| {
        if status < 0 || pointer.is_null() {
            return Err(invalid("Trusted local application data unavailable"));
        }
        let n = (0..32768)
            .find(|&i| unsafe { *pointer.add(i) } == 0)
            .ok_or_else(|| invalid("Known folder exceeds bound"))?;
        let value = String::from_utf16(unsafe { std::slice::from_raw_parts(pointer, n) })
            .map_err(|_| invalid("Invalid known folder"))?;
        let pin = WindowsPinnedDirectory::open_existing(Path::new(&value)).map_err(protected)?;
        canonical_directory(&pin)
    })();
    if !pointer.is_null() {
        unsafe {
            windows_sys::Win32::System::Com::CoTaskMemFree(pointer.cast());
        }
    }
    result
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelperContext {
    pub mode: SandboxMode,
    pub root: PathBuf,
    pub root_identity: WindowsFileIdentity,
    pub profile: Option<ProfileBinding>,
    pub image: ImageIdentity,
}
impl HelperContext {
    pub fn for_profile(profile: &BoundProfile, image: &HelperImage) -> io::Result<Self> {
        image.verify()?;
        let binding = profile.binding()?;
        Ok(Self {
            mode: match profile.mode() {
                ProfileMode::ReadOnly => SandboxMode::ReadOnly,
                ProfileMode::WorkspaceWrite => SandboxMode::WorkspaceWrite,
            },
            root: profile.canonical_root().to_owned(),
            root_identity: binding.root_identity,
            profile: Some(binding),
            image: image.proof(),
        })
    }
    pub fn for_full_access(root: &Path, image: &HelperImage) -> io::Result<Self> {
        image.verify()?;
        let root = WindowsPinnedDirectory::open_existing(root).map_err(protected)?;
        Ok(Self {
            mode: SandboxMode::FullAccess,
            root: PathBuf::from(profiles::canonical(&root)?),
            root_identity: root.identity(),
            profile: None,
            image: image.proof(),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Kind {
    Normal,
    AppContainer(String),
}
fn no_impersonation() -> io::Result<()> {
    let mut handle = null_mut();
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut handle) } != 0 {
        drop(unsafe { OwnedHandle::from_raw_handle(handle) });
        return Err(invalid("Impersonating helper thread refused"));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_NO_TOKEN as i32) {
        return Err(error);
    }
    Ok(())
}
fn kind(handle: &OwnedHandle) -> io::Result<Kind> {
    let mut app = 0u32;
    let mut returned = 0;
    if unsafe {
        GetTokenInformation(
            handle.as_raw_handle(),
            TokenIsAppContainer,
            (&mut app as *mut u32).cast(),
            4,
            &mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if returned != 4 || app > 1 {
        return Err(invalid("Invalid AppContainer token state"));
    }
    if app == 0 {
        return Ok(Kind::Normal);
    }
    let mut buffer = vec![0u64; 1024];
    if unsafe {
        GetTokenInformation(
            handle.as_raw_handle(),
            TokenAppContainerSid,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut returned,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if returned as usize > buffer.len() * 8
        || (returned as usize) < std::mem::size_of::<TOKEN_APPCONTAINER_INFORMATION>()
    {
        return Err(invalid("Invalid AppContainer SID buffer"));
    }
    let sid =
        unsafe { (*buffer.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()).TokenAppContainer };
    let start = buffer.as_ptr() as usize;
    let address = sid as usize;
    let end = start + returned as usize;
    if address < start || address.checked_add(8).is_none_or(|n| n > end) {
        return Err(invalid("AppContainer SID outside token buffer"));
    }
    let length = 8 + 4 * usize::from(unsafe { *sid.cast::<u8>().add(1) });
    if length > 68
        || address.checked_add(length).is_none_or(|n| n > end)
        || unsafe { IsValidSid(sid) } == 0
    {
        return Err(invalid("Invalid AppContainer SID"));
    }
    let mut text = null_mut();
    if unsafe {
        windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW(sid, &mut text)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let value = (|| {
        let n = (0..256)
            .find(|&n| unsafe { *text.add(n) } == 0)
            .ok_or_else(|| invalid("AppContainer SID string exceeds bound"))?;
        String::from_utf16(unsafe { std::slice::from_raw_parts(text, n) })
            .map_err(|_| invalid("Invalid AppContainer SID text"))
    })();
    unsafe {
        LocalFree(text.cast());
    }
    Ok(Kind::AppContainer(value?))
}
fn check_launch(kind: &Kind, full: bool) -> io::Result<()> {
    match (kind, full) {
        (Kind::Normal, true) | (Kind::AppContainer(_), false) => Ok(()),
        _ => Err(invalid("Helper launch mode does not match its OS token")),
    }
}
/// Constructed from the actual primary token, before reading stdin or auth home.
pub struct HelperToken {
    handle: OwnedHandle,
    kind: Kind,
    full: bool,
}
impl HelperToken {
    pub fn current(explicit_full_access: bool) -> io::Result<Self> {
        no_impersonation()?;
        let mut handle = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        let actual = kind(&handle)?;
        check_launch(&actual, explicit_full_access)?;
        Ok(Self {
            handle,
            kind: actual,
            full: explicit_full_access,
        })
    }
    pub fn requires_host_entry(&self) -> bool {
        self.full
    }
    pub fn admit(self, context: &HelperContext) -> io::Result<HelperAdmission> {
        if (context.mode == SandboxMode::FullAccess) != self.full {
            return Err(invalid("Helper context mode differs from launch"));
        }
        let root = WindowsPinnedDirectory::open_existing(&context.root).map_err(protected)?;
        if root.identity() != context.root_identity
            || profiles::canonical(&root)?
                != context
                    .root
                    .to_str()
                    .ok_or_else(|| invalid("Invalid helper root"))?
        {
            return Err(invalid("Helper root identity/path differs"));
        }
        let image = HelperImage::inspect(&std::env::current_exe()?)?;
        if image.proof() != context.image {
            return Err(invalid("Helper image identity differs"));
        }
        let folder = match (&self.kind, &context.profile) {
            (Kind::Normal, None) if self.full => None,
            (Kind::AppContainer(sid), Some(binding))
                if *sid == binding.sid
                    && binding.mode == ProfileMode::from_sandbox(context.mode)? =>
            {
                Some(profiles::attest_helper_binding(&root, binding)?)
            }
            _ => return Err(invalid("Helper profile/token binding differs")),
        };
        let admitted = HelperAdmission {
            token: self,
            root,
            image,
            folder,
            context: context.clone(),
        };
        admitted.verify()?;
        Ok(admitted)
    }
}
pub struct HelperAdmission {
    token: HelperToken,
    root: WindowsPinnedDirectory,
    image: HelperImage,
    folder: Option<WindowsPinnedDirectory>,
    context: HelperContext,
}
impl HelperAdmission {
    pub fn verify(&self) -> io::Result<()> {
        no_impersonation()?;
        if kind(&self.token.handle)? != self.token.kind {
            return Err(invalid("Helper token changed"));
        }
        self.root.revalidate().map_err(protected)?;
        self.image.verify()?;
        if let Some(folder) = &self.folder {
            folder.revalidate().map_err(protected)?;
            profiles::attest_helper_binding(
                &self.root,
                self.context
                    .profile
                    .as_ref()
                    .ok_or_else(|| invalid("Missing profile"))?,
            )?;
        }
        Ok(())
    }
    pub fn mode(&self) -> SandboxMode {
        self.context.mode
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> tempfile::TempDir {
        tempfile::tempdir_in(
            std::env::var_os("POLARIS_WINDOWS_HELPER_TEST_ROOT")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir),
        )
        .unwrap()
    }
    #[test]
    #[ignore = "Explicit normal-token native runner"]
    fn windows_helper_normal_unit_native_token_refuses_default_launch() {
        assert!(HelperToken::current(false).is_err());
        let token = HelperToken::current(true).unwrap();
        assert!(token.requires_host_entry());
        println!("ACTUAL_NORMAL_TOKEN=1");
    }
    #[test]
    fn windows_helper_unit_token_matrix_rejects_full_access_spoof() {
        let app = Kind::AppContainer("S-1-15-2-1".into());
        assert!(check_launch(&app, true).is_err());
        assert!(check_launch(&app, false).is_ok());
        assert!(check_launch(&Kind::Normal, false).is_err());
    }
    #[test]
    #[ignore = "Explicit normal-token native runner"]
    fn windows_helper_normal_unit_full_context_image_root_and_mode_binding() {
        let temp = fixture();
        let image = HelperImage::inspect(&std::env::current_exe().unwrap()).unwrap();
        let good = HelperContext::for_full_access(temp.path(), &image).unwrap();
        HelperToken::current(true)
            .unwrap()
            .admit(&good)
            .unwrap()
            .verify()
            .unwrap();
        let mut bad = good.clone();
        bad.image.sha256[0] ^= 1;
        assert!(HelperToken::current(true).unwrap().admit(&bad).is_err());
        let other = fixture();
        let other = HelperContext::for_full_access(other.path(), &image).unwrap();
        let mut bad = good.clone();
        bad.root_identity = other.root_identity;
        assert!(HelperToken::current(true).unwrap().admit(&bad).is_err());
        let mut bad = good.clone();
        bad.mode = SandboxMode::WorkspaceWrite;
        assert!(HelperToken::current(true).unwrap().admit(&bad).is_err());
    }
    #[test]
    #[ignore = "Explicit AppContainer-token native runner"]
    fn windows_helper_app_unit_actual_token_rejects_full_access_context() {
        let token = HelperToken::current(false).expect("Actual AppContainer token required");
        assert!(!token.requires_host_entry());
        assert!(HelperToken::current(true).is_err());
        let temp = fixture();
        let image = HelperImage::inspect(&std::env::current_exe().unwrap()).unwrap();
        let full = HelperContext::for_full_access(temp.path(), &image).unwrap();
        assert!(token.admit(&full).is_err());
        println!("ACTUAL_APP_CONTAINER_TOKEN=1");
    }
    #[test]
    fn windows_helper_unit_loaded_edit_retains_overlap_and_request_semantics() {
        let path = Path::new(r"D:\fixture\file.txt");
        assert!(crate::helper::edit_loaded(path, "aaa", "aa", "b").is_err());
        assert!(crate::helper::edit_loaded(path, "abc", "", "b").is_err());
        assert!(
            matches!(crate::helper::edit_loaded(path,"日本語\n","日本語","変更").unwrap(),crate::Mutation::Write{content,..} if content=="変更\n")
        );
    }
}
