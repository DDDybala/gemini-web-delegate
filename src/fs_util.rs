use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

use tempfile::NamedTempFile;

use crate::sandbox::strip_verbatim_prefix;

pub fn now_iso() -> String {
    let mut v = String::new();
    jiff::fmt::temporal::DateTimePrinter::new()
        .precision(Some(3))
        .print_timestamp(&jiff::Timestamp::now(), &mut v)
        .expect("timestamp");
    v
}

pub fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn write_atomic_inner(path: &Path, bytes: &[u8], secret: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if secret {
        fs::create_dir_all(parent)?;
    }
    let mut file = NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, false)
}
pub fn write_secret_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, true)
}

pub fn comparable_path(path: &Path) -> String {
    let mut text = strip_verbatim_prefix(path)
        .to_string_lossy()
        .replace('\\', "/");
    while text.len() > 1
        && text.ends_with('/')
        && !(text.len() == 3 && text.as_bytes().get(1) == Some(&b':'))
    {
        text.pop();
    }
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

pub fn canonical_ws_key(path: &Path) -> String {
    comparable_path(&fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

#[cfg(windows)]
pub fn process_identity(pid: u32) -> Option<String> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, FILETIME},
        System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let (mut c, mut e, mut k, mut u): (FILETIME, FILETIME, FILETIME, FILETIME) =
            std::mem::zeroed();
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
        CloseHandle(h);
        (ok != 0).then(|| format!("{pid}:{}:{}", c.dwHighDateTime, c.dwLowDateTime))
    }
}

#[cfg(target_os = "linux")]
pub fn process_identity(pid: u32) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let started = text.rsplit_once(") ")?.1.split_whitespace().nth(19)?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    Some(format!("{}:{pid}:{started}", boot.trim()))
}

#[cfg(all(unix, not(target_os = "linux")))]
pub fn process_identity(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "lstart="])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    let started = String::from_utf8(out.stdout).ok()?;
    (out.status.success() && !started.trim().is_empty())
        .then(|| format!("{pid}:{}", started.trim()))
}

#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    i32::try_from(pid).is_ok_and(|p| {
        p > 0
            && (unsafe { libc::kill(p, 0) } == 0
                || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
    })
}

#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    if pid == 0 {
        return false;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return io::Error::last_os_error().kind() == io::ErrorKind::PermissionDenied;
        }
        let mut exit = 0;
        let alive = GetExitCodeProcess(h, &mut exit) != 0 && exit == 259;
        CloseHandle(h);
        alive
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn write_atomic_creates_and_replaces_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("state.json");
        write_atomic(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");
        write_atomic(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");
    }

    #[test]
    fn comparable_path_normalizes_separators_and_trailing_slashes() {
        let normalized = comparable_path(Path::new("/tmp/gemlatch///"));
        assert_eq!(normalized, "/tmp/gemlatch");
        assert_eq!(comparable_path(Path::new("/")), "/");
    }

    #[test]
    fn current_process_is_alive() {
        let pid = std::process::id();
        assert!(process_alive(pid));
        assert!(!process_alive(0));
    }
}
