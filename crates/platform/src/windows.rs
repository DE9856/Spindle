//! [`Platform`] for Windows 11. Written on Linux and compile-checked only: verify on the
//! Windows laptop (`PLAN.md` step 13) and in the `windows-latest` CI job.

use crate::Platform;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Os;

// Process creation flags (winbase.h).
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn wide(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|d| !d.is_empty()).map(PathBuf::from)
}

/// A pipe name from the user name: letters, digits, `-`, `_`, `.` kept, the rest hex-escaped.
fn pipe_user(name: &str) -> String {
    name.chars()
        .flat_map(|c| {
            if c.is_ascii_alphanumeric() || "-_.".contains(c) {
                vec![c.to_ascii_lowercase()]
            } else {
                format!("~{:x}", c as u32).chars().collect()
            }
        })
        .collect()
}

/// `path:Zone.Identifier`: the NTFS stream holding a file's Mark of the Web.
fn zone_stream(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(":Zone.Identifier");
    PathBuf::from(s)
}

fn memory_status() -> Option<windows_sys::Win32::System::SystemInformation::MEMORYSTATUSEX> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: zeroed POD struct with its size set, as the API requires.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: valid out-pointer.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) };
    (ok != 0).then_some(m)
}

impl Platform for Os {
    /// Word/Excel/PowerPoint: ProgID -> CLSID -> a `LocalServer32` whose program exists (both
    /// registry views: 32-bit Office registers under WOW6432Node). LibreOffice: its UNO
    /// `InstallPath` (machine or user install, either view) holding `soffice.exe`.
    fn detect_office() -> spindle_core::OfficeInstall {
        use registry::{get, get_classes, get_machine};
        let com = |progid: &str| {
            let Some(clsid) = get_classes(&format!(r"{progid}\CLSID"), "") else { return false };
            [format!(r"CLSID\{clsid}\LocalServer32"), format!(r"WOW6432Node\CLSID\{clsid}\LocalServer32")]
                .iter()
                .filter_map(|k| get_classes(k, ""))
                .any(|cmd| crate::com_server_exists(&cmd))
        };
        let uno =
            [r"SOFTWARE\LibreOffice\UNO\InstallPath", r"SOFTWARE\WOW6432Node\LibreOffice\UNO\InstallPath"];
        let libreoffice = uno
            .iter()
            .flat_map(|k| [get_machine(k, ""), get(k, "")])
            .flatten()
            .map(PathBuf::from)
            .find(|dir| dir.join("soffice.exe").is_file());
        spindle_core::OfficeInstall {
            word: com("Word.Application"),
            excel: com("Excel.Application"),
            powerpoint: com("PowerPoint.Application"),
            libreoffice,
            notes: Vec::new(),
        }
    }

    /// Low integrity: from here on this process can write only what is labelled Low (the
    /// helper labels the job's `.part`/staging and scratch). If one of them isn't (a volume
    /// or folder where the helper may not set labels), or the job touches a network share
    /// (closed to Low), stay at Medium: the job must still work.
    fn sandbox_self(spec: &spindle_core::sandbox::Spec) -> crate::SelfReport {
        use crate::win_sandbox::{lower_self, not_on_network, writable_at_low};
        // Without a scratch folder the job's temp files go to the process's own temp folder
        // (engines create them: the XLSX writer, 7z): that one must be writable at Low too.
        let temp = spec.scratch.is_none().then(std::env::temp_dir);
        let writes =
            || spec.writes.iter().chain(spec.scratch.as_ref()).map(|w| w.0.as_path()).chain(temp.as_deref());
        let state = if crate::forced_missing("low_integrity") {
            Err(crate::FORCED_MISSING.into())
        } else {
            not_on_network(spec.reads.iter().map(|r| r.0.as_path()).chain(writes()))
                .and_then(|()| writes().try_for_each(writable_at_low))
                .and_then(|()| lower_self())
        };
        vec![("low_integrity", state)]
    }

    /// The helper joins its own kill-on-close job, so workers (started suspended, see
    /// [`Platform::confine`]) can never outlive it; then check that a worker job can be made.
    fn sandbox_setup() -> Result<(), String> {
        if let Err(e) = crate::win_sandbox::contain_children() {
            // Worker jobs still work; only a helper crash mid-spawn could leave one behind.
            eprintln!("spindle helper: own Job Object: {e}");
        }
        crate::win_sandbox::check_jobs()
    }

    /// A Job Object with `spec`'s limits. The worker starts suspended and without a console
    /// (a console would add a conhost process to the one-process job); [`crate::Confined::started`]
    /// puts it in the job and resumes it.
    fn confine(cmd: &mut Command, _name: &str, spec: &spindle_core::sandbox::Spec) -> crate::Confined {
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
        match crate::win_sandbox::Job::new(spec) {
            Ok(job) => {
                cmd.creation_flags(DETACHED_PROCESS | CREATE_SUSPENDED);
                crate::Confined { job: Some(job) }
            }
            Err(e) => {
                eprintln!("spindle helper: worker Job Object: {e}; running without it");
                crate::Confined::default()
            }
        }
    }

    /// `\\.\pipe\spindle-<user>`. Pipes live in one machine-wide namespace; the default pipe
    /// security only lets the creating user (and admins/SYSTEM) open it for writing.
    fn ipc_endpoint() -> std::io::Result<PathBuf> {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
        Ok(PathBuf::from(format!(r"\\.\pipe\spindle-{}", pipe_user(&user))))
    }

    fn detach(cmd: &mut Command) {
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        // CreateProcess passes on *every* inheritable handle, so the helper would keep our
        // stdout/stderr pipes open (null stdio doesn't stop that) and `spindle ... | tee`
        // would wait until the helper exits. Stop our std handles being inherited; later
        // `Stdio::inherit()` children are unaffected (std duplicates the handle for them).
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        for h in [
            std::io::stdin().as_raw_handle(),
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ] {
            if !h.is_null() {
                // SAFETY: a std handle of this process (or invalid, then the call just fails).
                unsafe { SetHandleInformation(h as _, HANDLE_FLAG_INHERIT, 0) };
            }
        }
    }

    /// The helper has no console: a console-subsystem child would otherwise open a window.
    fn hide_window(cmd: &mut Command) {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    /// No gentle signal for console-less processes: closing stdin is the stop request.
    fn request_stop(_pid: u32) {}

    /// Stop requests arrive as stdin EOF (`stop_on_eof`), which sets the flag itself.
    fn catch_terminate() {}

    fn free_space(dir: &Path) -> Option<u64> {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let w = wide(dir);
        let mut available = 0u64;
        // SAFETY: NUL-terminated wide path; out-pointers valid (unused ones NULL).
        let ok = unsafe {
            GetDiskFreeSpaceExW(w.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut())
        };
        (ok != 0).then_some(available)
    }

    fn available_memory() -> Option<u64> {
        memory_status().map(|m| m.ullAvailPhys)
    }

    fn total_memory() -> Option<u64> {
        memory_status().map(|m| m.ullTotalPhys)
    }

    fn start_writeback(_file: &std::fs::File, _offset: u64, _len: u64) {}

    fn sync_filesystem(_path: &Path) {}

    fn config_base() -> Option<PathBuf> {
        env_dir("APPDATA").map(|d| d.join("Spindle"))
    }

    fn state_base() -> Option<PathBuf> {
        env_dir("LOCALAPPDATA").map(|d| d.join("Spindle"))
    }

    /// The Downloads known folder (it can be moved, e.g. to another drive or OneDrive).
    fn downloads_base() -> Option<PathBuf> {
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath};
        let mut p: *mut u16 = std::ptr::null_mut();
        // SAFETY: valid GUID pointer and out-pointer; the result is freed below.
        let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, 0, std::ptr::null_mut(), &mut p) };
        if hr >= 0 && !p.is_null() {
            // SAFETY: a NUL-terminated wide string from the shell.
            let len = (0..).take_while(|&i| unsafe { *p.add(i) } != 0).count();
            let s = OsString::from_wide(unsafe { std::slice::from_raw_parts(p, len) });
            unsafe { CoTaskMemFree(p as *const _) };
            return Some(PathBuf::from(s));
        }
        if !p.is_null() {
            unsafe { CoTaskMemFree(p as *const _) };
        }
        env_dir("USERPROFILE").map(|h| h.join("Downloads"))
    }

    /// Copy the archive's `Zone.Identifier` stream to every extracted file.
    fn propagate_zone(archive: &Path, root: &Path) {
        let Ok(zone) = std::fs::read(zone_stream(archive)) else { return };
        let mut stack = vec![root.to_path_buf()];
        while let Some(p) = stack.pop() {
            match std::fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => {
                    if let Ok(rd) = std::fs::read_dir(&p) {
                        stack.extend(rd.filter_map(Result::ok).map(|e| e.path()));
                    }
                }
                Ok(m) if m.is_file() => {
                    let _ = std::fs::write(zone_stream(&p), &zone);
                }
                _ => {}
            }
        }
    }

    /// Display adapters (class GUID below): each instance subkey `0000`, `0001`, ... has
    /// the adapter's name and driver version.
    fn gpu_fingerprint() -> String {
        const DISPLAY: &str =
            r"SYSTEM\CurrentControlSet\Control\Class\{4d36e968-e325-11ce-bfc1-08002be10318}";
        (0..32)
            .filter_map(|i| {
                let key = format!(r"{DISPLAY}\{i:04}");
                let desc = registry::get_machine(&key, "DriverDesc")?;
                let version = registry::get_machine(&key, "DriverVersion").unwrap_or_default();
                Some(format!("{i:04} {desc} {version}"))
            })
            .collect::<Vec<_>>()
            .join(
                "
",
            )
    }
}

/// HKCU registry access for the Explorer menu (`explorer.rs` builds the keys).
pub(crate) mod registry {
    use std::io;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE,
        REG_SZ, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteTreeW,
        RegGetValueW, RegSetValueExW,
    };

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn check(code: u32, what: &str) -> io::Result<()> {
        if code == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::other(format!("{what}: {}", io::Error::from_raw_os_error(code as i32))))
        }
    }

    /// Create `HKCU\<path>` and set its string values (`""` = the default value).
    pub fn set(path: &str, values: &[(String, String)]) -> io::Result<()> {
        let mut key: HKEY = std::ptr::null_mut();
        let sub = w(path);
        // SAFETY: valid wide strings and out-pointer.
        let code = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                sub.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        };
        check(code, path)?;
        let mut result = Ok(());
        for (name, value) in values {
            let n = w(name);
            let v = w(value);
            let name_ptr = if name.is_empty() { std::ptr::null() } else { n.as_ptr() };
            // SAFETY: open key; data is a NUL-terminated UTF-16 buffer of the given byte length.
            let code =
                unsafe { RegSetValueExW(key, name_ptr, 0, REG_SZ, v.as_ptr().cast(), (v.len() * 2) as u32) };
            if let Err(e) = check(code, path) {
                result = Err(e);
                break;
            }
        }
        // SAFETY: key opened above.
        unsafe { RegCloseKey(key) };
        result
    }

    /// Delete `HKCU\<path>` and everything below it; a missing key is fine.
    pub fn delete_tree(path: &str) -> io::Result<()> {
        let sub = w(path);
        // SAFETY: valid wide string.
        let code = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, sub.as_ptr()) };
        if code == ERROR_FILE_NOT_FOUND { Ok(()) } else { check(code, path) }
    }

    /// A string value of `HKCU\<path>`, if present.
    pub fn get(path: &str, name: &str) -> Option<String> {
        get_in(HKEY_CURRENT_USER, path, name)
    }

    /// A string value of `HKLM\<path>` (read-only access), if present.
    pub fn get_machine(path: &str, name: &str) -> Option<String> {
        get_in(HKEY_LOCAL_MACHINE, path, name)
    }

    /// A string value of `HKCR\<path>` (machine + user classes merged), if present.
    pub fn get_classes(path: &str, name: &str) -> Option<String> {
        get_in(HKEY_CLASSES_ROOT, path, name)
    }

    /// REG_SZ, or REG_EXPAND_SZ expanded (COM server paths may use `%ProgramFiles%`).
    fn get_in(root: HKEY, path: &str, name: &str) -> Option<String> {
        let (sub, n) = (w(path), w(name));
        let mut bytes = 0u32;
        // SAFETY: size query with a NULL buffer.
        let code = unsafe {
            RegGetValueW(
                root,
                sub.as_ptr(),
                n.as_ptr(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut bytes,
            )
        };
        if code != ERROR_SUCCESS {
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        // SAFETY: buffer of `bytes` bytes.
        let code = unsafe {
            RegGetValueW(
                root,
                sub.as_ptr(),
                n.as_ptr(),
                RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if code != ERROR_SUCCESS {
            return None;
        }
        let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..end]))
    }

    /// Tell Explorer that file associations changed (menus refresh without a restart).
    pub fn associations_changed() {
        use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        // SAFETY: documented call with no items.
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as _, SHCNF_IDLIST, std::ptr::null(), std::ptr::null()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_fingerprint_lists_an_adapter() {
        // Every Windows machine has at least the Basic Display / Basic Render adapter.
        let f = Os::gpu_fingerprint();
        assert!(!f.is_empty(), "no display adapters found");
    }

    #[test]
    fn pipe_names() {
        assert_eq!(pipe_user("Deep Kumar"), "deep~20kumar");
        assert_eq!(pipe_user("दीपेश"), "~926~940~92a~947~936");
    }
}
