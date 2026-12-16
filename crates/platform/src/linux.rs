//! [`Platform`] for Linux (and other Unix systems where it compiles).

use crate::Platform;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Os;

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

fn xdg(var: &str, fallback: &str) -> Option<PathBuf> {
    match std::env::var_os(var).filter(|d| !d.is_empty()) {
        Some(d) => Some(PathBuf::from(d)),
        None => home().map(|h| h.join(fallback)),
    }
}

/// `XDG_DOWNLOAD_DIR="$HOME/Téléchargements"` -> that folder (absolute paths too).
fn parse_user_dirs(text: &str, home: &Path) -> Option<PathBuf> {
    let line = text.lines().map(str::trim).find(|l| l.starts_with("XDG_DOWNLOAD_DIR="))?;
    let value = line["XDG_DOWNLOAD_DIR=".len()..].trim_matches('"');
    let path = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None if value.starts_with('/') => PathBuf::from(value),
        None => return None,
    };
    // `$HOME/` alone means "no Downloads folder": use the default.
    (path != home).then_some(path)
}

/// One `/proc/meminfo` field, in bytes.
fn meminfo(key: &str) -> Option<u64> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = info.lines().find(|l| l.starts_with(key))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

impl Platform for Os {
    /// LibreOffice from the distro (`/usr/lib64` Fedora, `/usr/lib` Debian/Arch) or the
    /// upstream RPM/DEB (`/opt/libreofficeX.Y`). Flatpak and Snap builds can't be driven from
    /// outside their sandbox: noted, not used. No MS Office here.
    fn detect_office() -> spindle_core::OfficeInstall {
        let mut candidates: Vec<PathBuf> = ["/usr/lib64/libreoffice/program", "/usr/lib/libreoffice/program"]
            .iter()
            .map(PathBuf::from)
            .collect();
        if let Ok(rd) = std::fs::read_dir("/opt") {
            let mut opt: Vec<PathBuf> = rd
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("libreoffice"))
                .map(|e| e.path().join("program"))
                .collect();
            opt.sort();
            candidates.extend(opt.into_iter().rev()); // newest version first
        }
        let libreoffice = candidates.into_iter().find(|d| d.join("soffice").is_file());
        let mut notes = Vec::new();
        if libreoffice.is_none() {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            let flatpak = [
                PathBuf::from("/var/lib/flatpak/app/org.libreoffice.LibreOffice"),
                home.join(".local/share/flatpak/app/org.libreoffice.LibreOffice"),
            ];
            if flatpak.iter().any(|p| p.exists()) || Path::new("/snap/libreoffice").exists() {
                notes.push(
                    "LibreOffice from Flatpak or Snap can't be used; install the distro package (sudo dnf install libreoffice)."
                        .into(),
                );
            }
        }
        spindle_core::OfficeInstall { libreoffice, notes, ..Default::default() }
    }

    #[cfg(target_os = "linux")]
    fn sandbox_self(spec: &spindle_core::sandbox::Spec) -> crate::SelfReport {
        crate::confine_self::sandbox_self(spec, crate::forced_missing)
    }

    #[cfg(not(target_os = "linux"))]
    fn sandbox_self(_spec: &spindle_core::sandbox::Spec) -> crate::SelfReport {
        vec![("sandbox", Err("not built for this OS".into()))]
    }

    #[cfg(target_os = "linux")]
    fn sandbox_setup() -> Result<(), String> {
        crate::cgroup::setup()
    }

    #[cfg(not(target_os = "linux"))]
    fn sandbox_setup() -> Result<(), String> {
        Err("no worker limits on this OS".into())
    }

    fn confine(cmd: &mut Command, name: &str, spec: &spindle_core::sandbox::Spec) -> crate::Confined {
        use std::os::unix::process::CommandExt;
        #[cfg(target_os = "linux")]
        let group = crate::cgroup::WorkerGroup::new(name, spec.memory_bytes);
        #[cfg(not(target_os = "linux"))]
        let _ = name;
        let cpu = spec.cpu_secs;
        #[cfg(target_os = "linux")]
        let procs = group.as_ref().map(crate::cgroup::WorkerGroup::procs);
        // SAFETY: the closure only makes async-signal-safe calls (open/write/close/setrlimit)
        // on data prepared before the fork.
        unsafe {
            cmd.pre_exec(move || {
                #[cfg(target_os = "linux")]
                if let Some(p) = &procs {
                    crate::cgroup::join_from_child(p)?;
                }
                if cpu > 0 {
                    #[cfg(target_os = "linux")]
                    crate::cgroup::limit_cpu_from_child(cpu)?;
                }
                Ok(())
            });
        }
        crate::Confined {
            #[cfg(target_os = "linux")]
            group,
        }
    }

    /// `$XDG_RUNTIME_DIR/spindle.sock` (a per-user 0700 folder), else a 0700 `spindle-<uid>`
    /// folder in the temp dir. Never an abstract socket: those have no permissions, so any
    /// local user could connect.
    fn ipc_endpoint() -> std::io::Result<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
            return Ok(PathBuf::from(dir).join("spindle.sock"));
        }
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        // SAFETY: getuid never fails.
        let uid = unsafe { libc::getuid() };
        let dir = std::env::temp_dir().join(format!("spindle-{uid}"));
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
        Ok(dir.join("spindle.sock"))
    }

    fn detach(cmd: &mut Command) {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    fn hide_window(_cmd: &mut Command) {}

    fn request_stop(pid: u32) {
        // SAFETY: plain kill(2) on a pid we spawned.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }

    fn catch_terminate() {
        extern "C" fn on_term(_: libc::c_int) {
            // An atomic store is async-signal-safe.
            crate::TERMINATE.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        // SAFETY: installs a handler that only stores to an atomic.
        unsafe {
            libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }

    fn free_space(dir: &Path) -> Option<u64> {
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

    /// `MemAvailable` from `/proc/meminfo`.
    fn available_memory() -> Option<u64> {
        meminfo("MemAvailable:")
    }

    /// `MemTotal` from `/proc/meminfo`.
    fn total_memory() -> Option<u64> {
        meminfo("MemTotal:")
    }

    fn start_writeback(file: &std::fs::File, offset: u64, len: u64) {
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: valid fd; SYNC_FILE_RANGE_WRITE only queues writeback.
            unsafe {
                libc::sync_file_range(
                    file.as_raw_fd(),
                    offset as i64,
                    len as i64,
                    libc::SYNC_FILE_RANGE_WRITE,
                );
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (file, offset, len);
    }

    fn sync_filesystem(path: &Path) {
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

    fn config_base() -> Option<PathBuf> {
        xdg("XDG_CONFIG_HOME", ".config").map(|d| d.join("spindle"))
    }

    fn state_base() -> Option<PathBuf> {
        xdg("XDG_STATE_HOME", ".local/state").map(|d| d.join("spindle"))
    }

    /// `XDG_DOWNLOAD_DIR` from `user-dirs.dirs` (localised names), else `~/Downloads`.
    fn downloads_base() -> Option<PathBuf> {
        let home = home()?;
        let config = xdg("XDG_CONFIG_HOME", ".config")?;
        if let Ok(text) = std::fs::read_to_string(config.join("user-dirs.dirs"))
            && let Some(d) = parse_user_dirs(&text, &home)
        {
            return Some(d);
        }
        Some(home.join("Downloads"))
    }

    fn propagate_zone(_archive: &Path, _root: &Path) {}

    fn gpu_fingerprint() -> String {
        let read = |p: &Path| std::fs::read_to_string(p).map(|s| s.trim().to_owned()).unwrap_or_default();
        let mut lines = Vec::new();
        if let Ok(dir) = std::fs::read_dir("/sys/class/drm") {
            for e in dir.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                // `card0`, not connectors like `card0-eDP-1`.
                let n = name.strip_prefix("card").unwrap_or("");
                if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                let dev = e.path().join("device");
                let driver = std::fs::read_link(dev.join("driver"))
                    .ok()
                    .and_then(|l| l.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .unwrap_or_default();
                lines.push(format!(
                    "{name} {}:{} {driver}",
                    read(&dev.join("vendor")),
                    read(&dev.join("device"))
                ));
            }
        }
        lines.sort();
        lines.push(format!("nvidia {}", read(Path::new("/sys/module/nvidia/version"))));
        lines.push(format!("kernel {}", read(Path::new("/proc/sys/kernel/osrelease"))));
        lines.join(
            "
",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_is_private() {
        let p = Os::ipc_endpoint().unwrap();
        assert!(p.ends_with("spindle.sock"));
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(p.parent().unwrap()).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "socket folder must be private");
    }

    #[test]
    fn gpu_fingerprint_names_the_kernel() {
        let f = super::Os::gpu_fingerprint();
        assert!(f.lines().any(|l| l.starts_with("kernel ") && l.len() > 7), "{f}");
    }

    #[test]
    fn user_dirs() {
        let home = Path::new("/home/u");
        let p = |t: &str| parse_user_dirs(t, home);
        assert_eq!(
            p("# x\nXDG_DOWNLOAD_DIR=\"$HOME/Téléchargements\"\n").unwrap(),
            home.join("Téléchargements")
        );
        assert_eq!(p("XDG_DOWNLOAD_DIR=\"/data/dl\"").unwrap(), Path::new("/data/dl"));
        assert_eq!(p("XDG_DOWNLOAD_DIR=\"$HOME/\""), None);
        assert_eq!(p("XDG_MUSIC_DIR=\"$HOME/Music\""), None);
    }
}
