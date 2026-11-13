//! Native browser dispatch. The authorization URL is one shell item, never a
//! command line. Browser processes belong to the user, not to the login task.

use crate::AuthError;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use windows_sys::Win32::{
    Foundation::CloseHandle,
    System::Com::{
        COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
    },
    UI::{
        Shell::{
            SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
            ShellExecuteExW,
        },
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};

fn launch_error() -> AuthError {
    AuthError::Denied("browser_launcher_failed; open the displayed link manually".into())
}

fn validated_url(url: &str) -> Result<Vec<u16>, AuthError> {
    if url.len() > 16_384 || url.bytes().any(|b| b <= b' ' || b == 127) {
        return Err(launch_error());
    }
    let parsed = url::Url::parse(url).map_err(|_| launch_error())?;
    let issuer = url::Url::parse(crate::ISSUER).expect("fixed issuer URL");
    if parsed.origin() != issuer.origin()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/oauth/authorize"
        || parsed.fragment().is_some()
        || parsed.query().is_none_or(str::is_empty)
    {
        return Err(launch_error());
    }
    Ok(url.encode_utf16().chain(Some(0)).collect())
}

struct Apartment;
impl Apartment {
    fn initialize() -> Result<Self, AuthError> {
        // S_OK and S_FALSE both require a matching CoUninitialize. A worker
        // already in an incompatible apartment fails without changing it.
        let result = unsafe {
            CoInitializeEx(
                std::ptr::null(),
                (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
            )
        };
        if result < 0 {
            return Err(launch_error());
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn dispatch(
    url: &str,
    execute: impl FnOnce(&mut SHELLEXECUTEINFOW) -> bool,
) -> Result<(), AuthError> {
    let url = validated_url(url)?;
    let verb = [b'o' as u16, b'p' as u16, b'e' as u16, b'n' as u16, 0];
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC | SEE_MASK_NOCLOSEPROCESS,
        lpVerb: verb.as_ptr(),
        lpFile: url.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    let succeeded = execute(&mut info);
    // DDE/reused-browser activation may return no process handle. Close only
    // the optional handle, never terminate or wait for the user's browser.
    if !info.hProcess.is_null() {
        unsafe { CloseHandle(info.hProcess) };
    }
    if succeeded {
        Ok(())
    } else {
        Err(launch_error())
    }
}

struct CancelLaunch(Arc<AtomicBool>);
impl Drop for CancelLaunch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) async fn launch_browser(url: &str) -> Result<(), AuthError> {
    crate::windows_store::verify_current()?;
    validated_url(url)?;
    let url = url.to_owned();
    let cancelled = Arc::new(AtomicBool::new(false));
    let _cancel = CancelLaunch(Arc::clone(&cancelled));
    tokio::task::spawn_blocking(move || {
        let _apartment = Apartment::initialize()?;
        crate::windows_store::verify_current()?;
        if cancelled.load(Ordering::Acquire) {
            return Err(launch_error());
        }
        dispatch(&url, |info| unsafe { ShellExecuteExW(info) != 0 })
    })
    .await
    .map_err(|_| launch_error())?
}

#[cfg(test)]
mod tests;
