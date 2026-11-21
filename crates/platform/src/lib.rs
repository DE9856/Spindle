//! OS integration behind one trait (menus, IPC, sandbox, notify). Phase 2.
//! All OS-specific code lives in this crate; `core` takes these values as parameters.

use khepri_core::{Capabilities, PathRules};

/// Naming rules of the filesystem on this OS.
pub const PATH_RULES: PathRules = if cfg!(windows) { PathRules::WINDOWS } else { PathRules::UNIX };

/// Optional engines present on this machine. Office/LibreOffice detection comes in phase 6.
pub fn capabilities() -> Capabilities {
    Capabilities { office: false }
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
    use std::path::Path;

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
    fn free_space_of_temp_dir() {
        let free = super::free_space(&std::env::temp_dir()).expect("statvfs works on the temp dir");
        assert!(free > 0);
        assert!(super::free_space(std::path::Path::new("/definitely/not/here")).is_none());
    }
}
