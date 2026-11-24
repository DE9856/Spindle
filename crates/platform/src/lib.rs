//! OS integration (`CLAUDE.md`: OS code only here, behind one trait). [`Platform`] is
//! implemented once per OS, in `linux.rs` (all Unix) and `windows.rs`; the free functions
//! below are the crate's API and add what is the same everywhere (environment overrides,
//! test isolation). Menus and notifications have their own modules.

pub mod explorer;
pub mod menu;
mod notify;

#[cfg(unix)]
#[path = "linux.rs"]
mod os;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;

pub use notify::{notify, notify_now};
pub use os::Os;

use khepri_core::{Capabilities, PathRules};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Everything OS-specific the rest of Khepri needs. One implementation per OS ([`Os`]).
pub trait Platform {
    /// Default IPC endpoint: Linux `$XDG_RUNTIME_DIR/khepri.sock`, Windows
    /// `\\.\pipe\khepri-<user>`.
    fn ipc_endpoint() -> std::io::Result<PathBuf>;
    /// Make `cmd` (the helper) outlive its starter, with no terminal or console window.
    fn detach(cmd: &mut Command);
    /// Workers: no console window of their own (Windows); nothing elsewhere.
    fn hide_window(cmd: &mut Command);
    /// Ask a worker to stop gently (SIGTERM). The helper also closes the worker's stdin,
    /// which works everywhere, and kills it after a grace period.
    fn request_stop(pid: u32);
    /// Turn the gentle stop signal into [`TERMINATE`] for this process.
    fn catch_terminate();
    fn free_space(dir: &Path) -> Option<u64>;
    fn available_memory() -> Option<u64>;
    fn start_writeback(file: &std::fs::File, offset: u64, len: u64);
    fn sync_filesystem(path: &Path);
    /// Per-user folders without Khepri's overrides: config, state, Downloads.
    fn config_base() -> Option<PathBuf>;
    fn state_base() -> Option<PathBuf>;
    fn downloads_base() -> Option<PathBuf>;
    /// Mark of the Web: give every file under `root` the archive's zone (Windows).
    fn propagate_zone(archive: &Path, root: &Path);
    /// The installed GPUs and their driver versions, one line each: when this changes, the
    /// GPU encoder probe runs again.
    fn gpu_fingerprint() -> String;
}

/// Naming rules of the filesystem on this OS.
pub const PATH_RULES: PathRules = if cfg!(windows) { PathRules::WINDOWS } else { PathRules::UNIX };

/// Optional engines present on this machine. Office/LibreOffice detection comes in phase 6.
pub fn capabilities() -> Capabilities {
    Capabilities { office: false }
}

/// Start writing `len` bytes at `offset` of `file` to disk in the background, without
/// waiting. Done every few MB while an output grows, so the final fsync only waits for the
/// tail (1 GB: 550 -> 410 ms measured). No-op where unsupported.
pub fn start_writeback(file: &std::fs::File, offset: u64, len: u64) {
    Os::start_writeback(file, offset, len)
}

/// Flush everything written to the filesystem holding `path` (one call instead of an fsync
/// per extracted file). Linux `syncfs`; elsewhere a no-op for now.
pub fn sync_filesystem(path: &Path) {
    Os::sync_filesystem(path)
}

/// Memory the OS says can be used without swapping. `None` where unknown.
pub fn available_memory() -> Option<u64> {
    Os::available_memory()
}

/// Debug builds with `KHEPRI_STATE_DIR` set (every test) keep config and Downloads inside
/// it too, so tests never read the user's settings or write to their Downloads.
fn test_dir(sub: &str) -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        std::env::var_os("KHEPRI_STATE_DIR").map(|d| PathBuf::from(d).join(sub))
    } else {
        None
    }
}

/// Per-user state folder for history and logs (`CLAUDE.md`): `KHEPRI_STATE_DIR` if set,
/// else `$XDG_STATE_HOME/khepri` or `~/.local/state/khepri` (Windows: `%LOCALAPPDATA%\Khepri`).
pub fn state_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("KHEPRI_STATE_DIR") {
        return Some(PathBuf::from(p));
    }
    Os::state_base()
}

/// Per-user config folder (`settings.json`): `KHEPRI_CONFIG_DIR` if set, else
/// `$XDG_CONFIG_HOME/khepri` or `~/.config/khepri` (Windows: `%APPDATA%\Khepri`).
pub fn config_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("KHEPRI_CONFIG_DIR") {
        return Some(PathBuf::from(p));
    }
    test_dir("config").or_else(Os::config_base)
}

/// The settings file and what it says: defaults when it doesn't exist; defaults plus the
/// reason when it can't be read or parsed.
pub fn load_settings() -> (khepri_core::settings::Settings, Option<String>) {
    use khepri_core::settings::Settings;
    let Some(path) = config_dir().map(|d| d.join("settings.json")) else {
        return (Settings::default(), None);
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => match Settings::parse(&text) {
            Ok(s) => (s, None),
            Err(e) => (Settings::default(), Some(format!("{}: {e}", path.display()))),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Settings::default(), None),
        Err(e) => (Settings::default(), Some(format!("{}: {e}", path.display()))),
    }
}

/// The user's Downloads folder (`CLAUDE.md`: outputs go to `Downloads/Khepri/` when the
/// source folder can't be written). `KHEPRI_DOWNLOADS_DIR` overrides.
pub fn downloads_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("KHEPRI_DOWNLOADS_DIR") {
        return Some(PathBuf::from(p));
    }
    test_dir("Downloads").or_else(Os::downloads_base)
}

/// Where the helper listens. `KHEPRI_SOCKET` overrides (tests, several sessions).
pub fn ipc_endpoint() -> std::io::Result<PathBuf> {
    if let Some(p) = std::env::var_os("KHEPRI_SOCKET") {
        return Ok(PathBuf::from(p));
    }
    Os::ipc_endpoint()
}

/// The name to listen/connect on for `endpoint`. Windows only takes `\\.\pipe\...` names, so
/// any other path (tests set `KHEPRI_SOCKET` to a temp file) becomes a pipe named after a
/// hash of the path: still one helper per distinct path. Elsewhere the path itself.
pub fn ipc_name(endpoint: &Path) -> PathBuf {
    const PIPE_PREFIX: &str = r"\\.\pipe\";
    let is_pipe = endpoint
        .as_os_str()
        .to_string_lossy()
        .get(..PIPE_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(PIPE_PREFIX) || p.eq_ignore_ascii_case("//./pipe/"));
    if !cfg!(windows) || is_pipe {
        return endpoint.to_path_buf();
    }
    // FNV-1a 64 over the path's bytes.
    let hash = endpoint
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3));
    PathBuf::from(format!(r"{PIPE_PREFIX}khepri-path-{hash:016x}"))
}

/// Make `cmd` run detached: own process group, no terminal I/O or console window, so
/// closing the terminal (or the client exiting) doesn't take the helper down.
pub fn detach(cmd: &mut Command) {
    use std::process::Stdio;
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    Os::detach(cmd)
}

/// A worker process: no console window of its own.
pub fn hide_window(cmd: &mut Command) {
    Os::hide_window(cmd)
}

/// Set when this process was asked to stop gently (SIGTERM, or the helper closed our stdin):
/// a worker that can stop cleanly (extraction keeps the files it finished) checks this.
pub static TERMINATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set by [`catch_terminate`]: stop requests set [`TERMINATE`] instead of ending the process.
static CATCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Stop requests set [`TERMINATE`] for this process instead of ending it.
pub fn catch_terminate() {
    CATCHING.store(true, std::sync::atomic::Ordering::SeqCst);
    Os::catch_terminate()
}

/// A worker's stop request on every OS: when stdin reaches EOF (the helper dropped its end),
/// set [`TERMINATE`], or exit at once unless [`catch_terminate`] was called. Call after the
/// job line has been read.
pub fn stop_on_eof() {
    use std::io::Read;
    use std::sync::atomic::Ordering;
    let _ = std::thread::Builder::new().name("stop-on-eof".into()).spawn(|| {
        let mut sink = [0u8; 64];
        let mut stdin = std::io::stdin();
        while matches!(stdin.read(&mut sink), Ok(n) if n > 0) {}
        TERMINATE.store(true, Ordering::SeqCst);
        if !CATCHING.load(Ordering::SeqCst) {
            std::process::exit(143);
        }
    });
}

/// Ask a child process to stop (SIGTERM on Unix). The caller also closes its stdin and kills
/// it if it hasn't exited after a grace period.
pub fn request_stop(pid: u32) {
    Os::request_stop(pid)
}

/// GPUs + driver versions as text (Windows: display adapters' description and driver
/// version from the registry; Linux: DRM cards' PCI ids and driver, NVIDIA driver version,
/// kernel release). Only compared for equality.
pub fn gpu_fingerprint() -> String {
    Os::gpu_fingerprint()
}

/// Bytes available to this user on the volume holding `dir` (respects quotas / reserved
/// blocks). `None` if the OS can't tell (some network filesystems): callers skip the check.
pub fn free_space(dir: &Path) -> Option<u64> {
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    Os::free_space(dir)
}

/// Mark of the Web (`CLAUDE.md` archive rule 5): files extracted from a downloaded archive
/// keep its zone, so Windows still warns before running them. No-op elsewhere.
pub fn propagate_zone(archive: &Path, root: &Path) {
    Os::propagate_zone(archive, root)
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "linux")]
    fn available_memory_is_reported() {
        assert!(super::available_memory().unwrap() > 64 * 1024 * 1024);
    }

    #[test]
    fn free_space_of_temp_dir() {
        let free = super::free_space(&std::env::temp_dir()).expect("the OS reports the temp dir's space");
        assert!(free > 0);
        assert!(super::free_space(std::path::Path::new("/definitely/not/here")).is_none());
    }
}
