//! Security-significant owner/group/DACL snapshot. SACLs are never requested or set.
use polaris_auth::protection::WindowsDirectorySecurity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{io, mem::size_of, os::windows::io::AsRawHandle, ptr::null_mut};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{
    GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows_sys::Win32::Security::*;

const CONTROL: u16 = SE_DACL_PRESENT
    | SE_DACL_PROTECTED
    | SE_DACL_DEFAULTED
    | SE_DACL_AUTO_INHERITED
    | SE_DACL_AUTO_INHERIT_REQ
    | 3;
/// Set by the OS automatic-inheritance model whenever SetSecurityInfo writes a
/// DACL. It grants no access and no supported API clears it alone, so only a
/// recorded transition may observe it newly set (see `landed`).
pub(super) const AUTO_INHERITED: u16 = SE_DACL_AUTO_INHERITED;
pub(super) const READ_EXECUTE: u32 = 0x0012_00a9;
pub(super) const MODIFY: u32 = 0x0013_01bf;
fn invalid(message: &str) -> io::Error {
    io::Error::other(message.to_owned())
}
fn native(error: u32) -> io::Result<()> {
    if error == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(error as i32))
    }
}
fn protection(error: polaris_auth::AuthError) -> io::Error {
    io::Error::other(error.to_string())
}
struct Allocation(PSECURITY_DESCRIPTOR);
impl Drop for Allocation {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Descriptor {
    pub owner: Vec<u8>,
    pub group: Vec<u8>,
    pub control: u16,
    pub revision: u8,
    pub aces: Vec<Vec<u8>>,
}
impl Descriptor {
    pub fn validate(&self) -> io::Result<()> {
        if self.control & !CONTROL != 0
            || self.control & SE_DACL_PRESENT == 0
            || self.control & SE_DACL_DEFAULTED != 0
            || ![2, 4].contains(&self.revision)
            || !valid_sid(&self.owner)
            || !valid_sid(&self.group)
            || self.aces.len() > 4096
        {
            return Err(invalid("Unsupported owner/group/DACL descriptor"));
        }
        let mut inherited = false;
        let mut allow = false;
        for ace in &self.aces {
            if ace.len() < 16
                || ace.len() % 4 != 0
                || usize::from(u16::from_le_bytes([ace[2], ace[3]])) != ace.len()
                || ![0, 1].contains(&ace[0])
                || !valid_sid(&ace[8..])
            {
                return Err(invalid("Unsupported or malformed DACL ACE"));
            }
            if ace[1] & 0x10 != 0 {
                inherited = true;
            } else {
                if inherited {
                    return Err(invalid("Noncanonical explicit/inherited DACL order"));
                }
                if ace[0] == 0 {
                    allow = true;
                } else if allow {
                    return Err(invalid("Noncanonical explicit deny order"));
                }
            }
        }
        if 8 + self.aces.iter().map(Vec::len).sum::<usize>() > u16::MAX as usize {
            return Err(invalid("DACL exceeds native bound"));
        }
        Ok(())
    }
    pub fn digest(&self) -> io::Result<[u8; 32]> {
        self.validate()?;
        Ok(Sha256::digest(serde_json::to_vec(self)?).into())
    }
    pub fn add(&self, delta: &[u8]) -> io::Result<Self> {
        let mut after = self.clone();
        let index = after
            .aces
            .iter()
            .position(|ace| ace[1] & 0x10 != 0)
            .unwrap_or(after.aces.len());
        after.aces.insert(index, delta.to_owned());
        after.validate()?;
        Ok(after)
    }
    /// The same descriptor with only SE_DACL_AUTO_INHERITED set.
    pub fn latched(&self) -> Self {
        let mut value = self.clone();
        value.control |= AUTO_INHERITED;
        value
    }
    /// The only root shape whose native write/revoke round trip is measured:
    /// a protected DACL without AUTO_INHERIT_REQ and with explicit ACEs only.
    pub fn admissible(&self) -> bool {
        self.control & SE_DACL_PROTECTED != 0
            && self.control & SE_DACL_AUTO_INHERIT_REQ == 0
            && self.aces.iter().all(|ace| ace[1] & 0x10 == 0)
    }
    pub fn has_excess(&self, sid: &[u8], mask: u32) -> bool {
        self.aces.iter().any(|ace| {
            ace[0] == 0
                && &ace[8..] == sid
                && u32::from_le_bytes(ace[4..8].try_into().expect("ACE mask")) & !mask != 0
        })
    }
    fn encoded(&self) -> io::Result<Vec<u32>> {
        self.validate()?;
        let size = 8 + self.aces.iter().map(Vec::len).sum::<usize>();
        let mut bytes = Vec::with_capacity(size);
        bytes.extend([self.revision, 0]);
        bytes.extend((size as u16).to_le_bytes());
        bytes.extend((self.aces.len() as u16).to_le_bytes());
        bytes.extend([0, 0]);
        for ace in &self.aces {
            bytes.extend(ace);
        }
        let mut words = vec![0u32; size.div_ceil(4)];
        // SAFETY: aligned destination is sufficient for the checked ACL buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), words.as_mut_ptr().cast::<u8>(), size);
        }
        if unsafe { IsValidAcl(words.as_ptr().cast()) } == 0 {
            return Err(invalid("Constructed DACL is invalid"));
        }
        Ok(words)
    }
}
/// A recorded DACL write landed when the readback is exactly the recorded
/// value, or that value with only SE_DACL_AUTO_INHERITED newly set. Every other
/// byte, including the remaining control bits and the ACE order, stays exact.
pub(super) fn landed(recorded: &Descriptor, observed: &Descriptor) -> bool {
    observed == recorded
        || (recorded.control & AUTO_INHERITED == 0 && *observed == recorded.latched())
}
pub(super) fn valid_sid(bytes: &[u8]) -> bool {
    bytes.len() >= 8
        && bytes[0] == 1
        && bytes[1] <= 15
        && bytes.len() == 8 + 4 * usize::from(bytes[1])
}
pub(super) fn sid_text(bytes: &[u8]) -> io::Result<String> {
    if !valid_sid(bytes) {
        return Err(invalid("Invalid SID encoding"));
    }
    let authority = bytes[2..8]
        .iter()
        .fold(0u64, |n, b| (n << 8) | u64::from(*b));
    let mut text = format!("S-1-{authority}");
    for part in bytes[8..].chunks_exact(4) {
        text.push_str(&format!(
            "-{}",
            u32::from_le_bytes(part.try_into().expect("SID subauthority"))
        ));
    }
    Ok(text)
}
pub(super) fn allow(sid: &[u8], mask: u32) -> io::Result<Vec<u8>> {
    if !valid_sid(sid) || ![READ_EXECUTE, MODIFY].contains(&mask) {
        return Err(invalid("Invalid AppContainer grant delta"));
    }
    let mut bytes = vec![0, 3];
    bytes.extend(((8 + sid.len()) as u16).to_le_bytes());
    bytes.extend(mask.to_le_bytes());
    bytes.extend(sid);
    Ok(bytes)
}
fn sid_bytes(sid: PSID) -> io::Result<Vec<u8>> {
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return Err(invalid("Invalid descriptor SID"));
    }
    let length = unsafe { GetLengthSid(sid) } as usize;
    if !(8..=68).contains(&length) {
        return Err(invalid("Descriptor SID exceeds bound"));
    }
    Ok(unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), length) }.to_vec())
}
pub(super) fn read(handle: &WindowsDirectorySecurity) -> io::Result<Descriptor> {
    read_native(handle.as_raw_handle(), || {
        handle.revalidate().map_err(protection)
    })
}
pub(super) fn read_file(
    file: &polaris_auth::protection::WindowsPinnedFile,
) -> io::Result<Descriptor> {
    read_native(file.as_raw_handle(), || {
        file.revalidate().map_err(protection)
    })
}
fn read_native(
    raw: windows_sys::Win32::Foundation::HANDLE,
    revalidate: impl Fn() -> io::Result<()>,
) -> io::Result<Descriptor> {
    revalidate()?;
    let (mut owner, mut group, mut dacl, mut descriptor) =
        (null_mut(), null_mut(), null_mut(), null_mut());
    let result = unsafe {
        GetSecurityInfo(
            raw,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | GROUP_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            &mut group,
            &mut dacl,
            null_mut(),
            &mut descriptor,
        )
    };
    let allocation = Allocation(descriptor);
    native(result)?;
    if descriptor.is_null()
        || dacl.is_null()
        || unsafe { IsValidSecurityDescriptor(descriptor) } == 0
        || unsafe { IsValidAcl(dacl) } == 0
    {
        return Err(invalid("Missing/NULL or invalid root DACL"));
    }
    let mut control = 0;
    let mut revision = 0;
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut info: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut aces = Vec::new();
    if info.AceCount > 4096 || info.AclBytesInUse > u16::MAX as u32 {
        return Err(invalid("Root DACL exceeds bound"));
    }
    for index in 0..info.AceCount {
        let mut pointer = null_mut();
        if unsafe { GetAce(dacl, index, &mut pointer) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let header = unsafe { &*pointer.cast::<ACE_HEADER>() };
        aces.push(
            unsafe {
                std::slice::from_raw_parts(pointer.cast::<u8>(), usize::from(header.AceSize))
            }
            .to_vec(),
        );
    }
    let value = Descriptor {
        owner: sid_bytes(owner)?,
        group: sid_bytes(group)?,
        control: control & CONTROL,
        revision: unsafe { (*dacl).AclRevision },
        aces,
    };
    value.validate()?;
    revalidate()?;
    drop(allocation);
    Ok(value)
}
/// Write `after` over exactly `before` and return the observed descriptor,
/// which `landed` has accepted as `after`.
pub(super) fn write(
    handle: &WindowsDirectorySecurity,
    before: &Descriptor,
    after: &Descriptor,
) -> io::Result<Descriptor> {
    super::super::preflight().map_err(|e| invalid(&e.to_string()))?;
    before.validate()?;
    after.validate()?;
    if before.owner != after.owner
        || before.group != after.group
        || before.control != after.control
        || before.revision != after.revision
    {
        return Err(invalid(
            "Grant cannot change owner/group/protection/inheritance flags",
        ));
    }
    if read(handle)? != *before {
        return Err(invalid("Root descriptor drifted before DACL mutation"));
    }
    let dacl = after.encoded()?;
    // Only the DACL is set; owner, group, SACL and the protection flag are not
    // passed. The OS may still set SE_DACL_AUTO_INHERITED, which `landed` admits.
    native(unsafe {
        SetSecurityInfo(
            handle.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl.as_ptr().cast(),
            std::ptr::null(),
        )
    })?;
    handle.revalidate().map_err(protection)?;
    let observed = read(handle)?;
    if !landed(after, &observed) {
        return Err(invalid(
            "Root descriptor readback differs; grant journal retained",
        ));
    }
    Ok(observed)
}
