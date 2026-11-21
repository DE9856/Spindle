//! OS integration behind one trait (menus, IPC, sandbox, notify). Phase 2.
//! All OS-specific code lives in this crate; `core` takes these values as parameters.

use khepri_core::{Capabilities, PathRules};

/// Naming rules of the filesystem on this OS.
pub const PATH_RULES: PathRules = if cfg!(windows) { PathRules::WINDOWS } else { PathRules::UNIX };

/// Optional engines present on this machine. Office/LibreOffice detection comes in phase 6.
pub fn capabilities() -> Capabilities {
    Capabilities { office: false }
}

/// Give freed heap memory back to the OS between jobs. libvips and FFmpeg allocate from many
/// threads, and glibc keeps those arenas: a long batch otherwise grows ~10 MB per photo.
pub fn release_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only returns free pages; safe to call any time.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Start writing `len` bytes at `offset` of `file` to disk in the background, without
/// waiting. Done every few MB while an output grows, so the final fsync only waits for the
/// tail (1 GB: 550 -> 410 ms measured). No-op where unsupported.
pub fn start_writeback(file: &std::fs::File, offset: u64, len: u64) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: valid fd; SYNC_FILE_RANGE_WRITE only queues writeback.
        unsafe {
            libc::sync_file_range(file.as_raw_fd(), offset as i64, len as i64, libc::SYNC_FILE_RANGE_WRITE);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (file, offset, len);
}

/// Flush everything written to the filesystem holding `path` (one call instead of an fsync
/// per extracted file). Linux `syncfs`; elsewhere a no-op for now.
pub fn sync_filesystem(path: &std::path::Path) {
    #[cfg(target_os = "linux")]
    if let Ok(f) = std::fs::File::open(path) {
        use std::os::fd::AsRawFd;
        // SAFETY: valid fd.
        unsafe {
            libc::syncfs(f.as_raw_fd());
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = path;
}

/// Memory the OS says can be used without swapping (Linux `MemAvailable`). `None` where
/// unknown (Windows: phase 2).
pub fn available_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let info = std::fs::read_to_string("/proc/meminfo").ok()?;
        let line = info.lines().find(|l| l.starts_with("MemAvailable:"))?;
        let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
        Some(kb * 1024)
    }
    #[cfg(not(target_os = "linux"))]
    None
}

/// Per-user state folder for history and logs (`CLAUDE.md`): `KHEPRI_STATE_DIR` if set,
/// else `$XDG_STATE_HOME/khepri` or `~/.local/state/khepri` (Windows: `%LOCALAPPDATA%\\Khepri`).
pub fn state_dir() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if let Some(p) = std::env::var_os("KHEPRI_STATE_DIR") {
        return Some(PathBuf::from(p));
    }
    #[cfg(windows)]
    {
        return std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Khepri"));
    }
    #[cfg(not(windows))]
    {
        if let Some(d) = std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()) {
            return Some(PathBuf::from(d).join("khepri"));
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state/khepri"))
    }
}

/// Where the helper listens. `KHEPRI_SOCKET` overrides (tests, several sessions).
/// Linux: `$XDG_RUNTIME_DIR/khepri.sock` (a per-user 0700 folder), else a 0700 `khepri-<uid>`
/// folder in the temp dir. Never an abstract socket: those have no permissions, so any local
/// user could connect.
pub fn ipc_endpoint() -> std::io::Result<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("KHEPRI_SOCKET") {
        return Ok(std::path::PathBuf::from(p));
    }
    imp::ipc_endpoint()
}

/// Make `cmd` run detached: own process group, no terminal I/O, so closing the terminal (or
/// the client exiting) doesn't take the helper down.
pub fn detach(cmd: &mut std::process::Command) {
    use std::process::Stdio;
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
}

/// Set by SIGTERM after [`catch_terminate`]: a worker that can stop cleanly (extraction keeps
/// the files it finished) checks this instead of dying on the signal.
pub static TERMINATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turn SIGTERM into a flag ([`TERMINATE`]) for this process. Unix only; elsewhere a no-op.
pub fn catch_terminate() {
    #[cfg(unix)]
    {
        extern "C" fn on_term(_: libc::c_int) {
            // An atomic store is async-signal-safe.
            TERMINATE.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // SAFETY: installs a handler that only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }
}

/// Ask a child process to stop (SIGTERM on Unix). The caller kills it if it hasn't exited
/// after a grace period. No-op where there is no gentle signal (Windows: kill directly).
pub fn request_stop(pid: u32) {
    #[cfg(unix)]
    // SAFETY: plain kill(2) on a pid we spawned.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Bytes available to this user on the volume holding `dir` (respects quotas / reserved
/// blocks). `None` if the OS can't tell (some network filesystems): callers skip the check.
pub fn free_space(dir: &std::path::Path) -> Option<u64> {
    let dir = if dir.as_os_str().is_empty() { std::path::Path::new(".") } else { dir };
    imp::free_space(dir)
}

#[cfg(unix)]
mod imp {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    pub fn ipc_endpoint() -> std::io::Result<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
            return Ok(PathBuf::from(dir).join("khepri.sock"));
        }
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        // SAFETY: getuid never fails.
        let uid = unsafe { libc::getuid() };
        let dir = std::env::temp_dir().join(format!("khepri-{uid}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        // Someone else's folder (or a symlink planted in /tmp) must not be used.
        let m = std::fs::symlink_metadata(&dir)?;
        if !m.is_dir() || m.uid() != uid || m.permissions().mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is not a private folder owned by you", dir.display()),
            ));
        }
        Ok(dir.join("khepri.sock"))
    }

    pub fn free_space(dir: &Path) -> Option<u64> {
        let c = CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut s = std::mem::MaybeUninit::<libc::statvfs>::zeroed();
        // SAFETY: valid C string and out-pointer; statvfs fills the struct on success.
        if unsafe { libc::statvfs(c.as_ptr(), s.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: initialised by the successful call.
        let s = unsafe { s.assume_init() };
        // Field widths differ between Unix systems (u32 on some): widen explicitly.
        #[allow(clippy::useless_conversion)]
        Some(u64::from(s.f_bavail).saturating_mul(u64::from(s.f_frsize)))
    }
}

#[cfg(windows)]
mod imp {
    /// Phase 2b: named pipe `\\.\pipe\khepri-<user>`.
    pub fn ipc_endpoint() -> std::io::Result<std::path::PathBuf> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "Windows IPC arrives in phase 2b"))
    }

    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    pub fn free_space(dir: &Path) -> Option<u64> {
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let mut available = 0u64;
        // SAFETY: NUL-terminated wide path; out-pointers valid (unused ones NULL).
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut())
        };
        (ok != 0).then_some(available)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "linux")]
    fn available_memory_is_reported() {
        assert!(super::available_memory().unwrap() > 64 * 1024 * 1024);
    }

    #[test]
    #[cfg(unix)]
    fn endpoint_is_private() {
        let p = super::ipc_endpoint().unwrap();
        assert!(p.ends_with("khepri.sock"));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(p.parent().unwrap()).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "socket folder must be private");
    }

    #[test]
    fn free_space_of_temp_dir() {
        let free = super::free_space(&std::env::temp_dir()).expect("statvfs works on the temp dir");
        assert!(free > 0);
        assert!(super::free_space(std::path::Path::new("/definitely/not/here")).is_none());
    }
}
