//! Windows read-only git (spec 4-5): Git for Windows from its registered
//! install path, never PATH; the user's configuration left out as on Unix;
//! the child kept in a job so the deadline stops the whole tree.
use super::{GitReadError, MAX_GIT_OUTPUT_BYTES};
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::os::windows::{ffi::OsStringExt, io::AsRawHandle, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};

/// `<InstallPath>\cmd\git.exe` from `HKLM\SOFTWARE\GitForWindows`.
pub(super) fn git_executable() -> Option<PathBuf> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key: Vec<u16> = "SOFTWARE\\GitForWindows\0".encode_utf16().collect();
    let value: Vec<u16> = "InstallPath\0".encode_utf16().collect();
    let mut buffer = vec![0u16; 1024];
    let mut size = (buffer.len() * 2) as u32;
    // SAFETY: the buffers are NUL-terminated or sized as passed.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != 0 {
        return None;
    }
    let units = (size as usize / 2).saturating_sub(1).min(buffer.len());
    buffer.truncate(units);
    let install = PathBuf::from(OsString::from_wide(&buffer));
    let git = install.join(r"cmd\git.exe");
    (install.is_absolute() && git.is_file()).then_some(git)
}

/// The directory the open handle refers to, without the `\\?\` prefix, since
/// a process working directory cannot be verbatim.
fn directory_of(root: &File) -> Result<PathBuf, GitReadError> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };
    let mut buffer = vec![0u16; 1024];
    // SAFETY: the buffer length is passed and the handle is open.
    let length = unsafe {
        GetFinalPathNameByHandleW(
            root.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
        )
    } as usize;
    if length == 0 || length >= buffer.len() {
        return Err(GitReadError);
    }
    buffer.truncate(length);
    let text = OsString::from_wide(&buffer).to_string_lossy().into_owned();
    let plain = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).to_owned()
    };
    let path = PathBuf::from(plain);
    path.is_dir().then_some(path).ok_or(GitReadError)
}

fn windows_directory() -> Result<OsString, GitReadError> {
    use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
    let mut buffer = vec![0u16; 260];
    // SAFETY: the buffer length is passed.
    let length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) };
    if length == 0 || length as usize >= buffer.len() {
        return Err(GitReadError);
    }
    buffer.truncate(length as usize);
    Ok(OsString::from_wide(&buffer))
}

/// A kill-on-close job; dropping it stops anything still inside.
struct Job(HANDLE);
impl Job {
    fn new() -> Result<Self, GitReadError> {
        // SAFETY: anonymous job with default security.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(GitReadError);
        }
        let job = Self(handle);
        // SAFETY: zeroed is a valid limit structure; only the flag is set.
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(GitReadError);
        }
        Ok(job)
    }
    fn terminate(&self) {
        // SAFETY: the job handle is open.
        unsafe { TerminateJobObject(self.0, 1) };
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: closing the last handle kills remaining members.
        unsafe { CloseHandle(self.0) };
    }
}

/// One bounded, read-only git call inside the directory `root` refers to.
/// Same contract as the Unix call: no identity, no user or system
/// configuration, hooks/fsmonitor/external diff/pagers off, stopped at
/// `deadline` or past `MAX_GIT_OUTPUT_BYTES`.
pub fn read_only_git(
    root: &File,
    args: &[&str],
    deadline: Instant,
) -> Result<Vec<u8>, GitReadError> {
    if Instant::now() >= deadline {
        return Err(GitReadError);
    }
    let git = git_executable().ok_or(GitReadError)?;
    let cwd = directory_of(root)?;
    let mut command = Command::new(&git);
    command
        .env_clear()
        .env("SystemRoot", windows_directory()?)
        .env("PATH", git.parent().unwrap_or(Path::new("")))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        .env("GIT_NO_LAZY_FETCH", "1")
        .args([
            "--no-pager",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=NUL",
            "-c",
            "core.attributesFile=NUL",
            "-c",
            "diff.external=",
            "-c",
            "log.showSignature=false",
            "-c",
            "core.worktree=.",
            "-c",
            "core.bare=false",
            "-c",
            "status.renames=false",
        ])
        .args(args)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let job = Job::new()?;
    let mut child = command.spawn().map_err(|_| GitReadError)?;
    // ponytail: assigned right after spawn, so a grandchild started in that
    // instant would escape the job. Read-only git starts none; spawn
    // suspended with a job list if that ever changes.
    // SAFETY: both handles are open.
    if unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle()) } == 0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err(GitReadError);
    }
    let mut out = child.stdout.take().ok_or(GitReadError)?;
    // Anonymous pipes cannot be polled without blocking, so a reader thread
    // takes at most one byte past the bound.
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = (&mut out)
            .take(MAX_GIT_OUTPUT_BYTES as u64 + 1)
            .read_to_end(&mut bytes);
        result.map(|_| bytes)
    });
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                job.terminate();
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(GitReadError);
            }
        }
    };
    // The child is gone; anything left in the job is stopped by the drop.
    drop(job);
    let bytes = reader
        .join()
        .map_err(|_| GitReadError)?
        .map_err(|_| GitReadError)?;
    if bytes.len() > MAX_GIT_OUTPUT_BYTES || !status.success() {
        return Err(GitReadError);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_directory(path: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
    }

    #[test]
    fn windows_git_runs_from_the_registered_install_in_the_handle_directory() {
        let Some(git) = git_executable() else {
            eprintln!("Git for Windows is not installed; nothing to check");
            return;
        };
        assert!(
            git.is_absolute() && git.ends_with(r"cmd\git.exe"),
            "{git:?}"
        );
        let temp = tempfile::tempdir().unwrap();
        let status = Command::new(&git)
            .args(["init", "-q"])
            .current_dir(temp.path())
            .status()
            .unwrap();
        assert!(status.success());
        let root = open_directory(temp.path());
        let deadline = Instant::now() + Duration::from_secs(20);
        let out = read_only_git(&root, &["rev-parse", "--is-inside-work-tree"], deadline).unwrap();
        assert_eq!(String::from_utf8_lossy(&out).trim(), "true");
        // A failing command is an error, not empty success.
        assert!(read_only_git(&root, &["rev-parse", "--verify", "HEAD"], deadline).is_err());
    }

    #[test]
    fn windows_git_refuses_after_the_deadline_without_starting() {
        let temp = tempfile::tempdir().unwrap();
        let root = open_directory(temp.path());
        assert!(read_only_git(&root, &["--version"], Instant::now()).is_err());
    }

    #[test]
    fn windows_git_working_directory_drops_the_verbatim_prefix() {
        let temp = tempfile::tempdir().unwrap();
        let root = open_directory(temp.path());
        let directory = directory_of(&root).unwrap();
        assert!(!directory.to_string_lossy().starts_with(r"\\?\"));
        assert_eq!(
            directory.canonicalize().unwrap(),
            temp.path().canonicalize().unwrap()
        );
    }
}
