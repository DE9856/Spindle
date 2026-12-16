//! OS integration (`CLAUDE.md`: OS code only here, behind one trait). [`Platform`] is
//! implemented once per OS, in `linux.rs` (all Unix) and `windows.rs`; the free functions
//! below are the crate's API and add what is the same everywhere (environment overrides,
//! test isolation). Menus and notifications have their own modules.

#[cfg(target_os = "linux")]
mod cgroup;
#[cfg(target_os = "linux")]
mod confine_self;
pub mod explorer;
pub mod menu;
mod notify;
#[cfg(windows)]
mod win_sandbox;

#[cfg(unix)]
#[path = "linux.rs"]
mod os;
#[cfg(windows)]
#[path = "windows.rs"]
mod os;

pub use notify::{notify, notify_now, open_path, reveal};
pub use os::Os;

use spindle_core::office::OfficeChoice;
use spindle_core::{Capabilities, OfficeInstall, PathRules};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Everything OS-specific the rest of Spindle needs. One implementation per OS ([`Os`]).
pub trait Platform {
    /// Default IPC endpoint: Linux `$XDG_RUNTIME_DIR/spindle.sock`, Windows
    /// `\\.\pipe\spindle-<user>`.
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
    fn total_memory() -> Option<u64>;
    fn start_writeback(file: &std::fs::File, offset: u64, len: u64);
    fn sync_filesystem(path: &Path);
    /// Per-user folders without Spindle's overrides: config, state, Downloads.
    fn config_base() -> Option<PathBuf>;
    fn state_base() -> Option<PathBuf>;
    fn downloads_base() -> Option<PathBuf>;
    /// Mark of the Web: give every file under `root` the archive's zone (Windows).
    fn propagate_zone(archive: &Path, root: &Path);
    /// The installed GPUs and their driver versions, one line each: when this changes, the
    /// GPU encoder probe runs again.
    fn gpu_fingerprint() -> String;
    /// Once per helper, before any worker: prepare OS limits for workers (Linux: a delegated
    /// systemd scope for cgroups). `Err` says which layer is missing; workers still run.
    fn sandbox_setup() -> Result<(), String>;
    /// Put the limits of `spec` on the worker `cmd` is about to start (`name`: unique per
    /// attempt). Keep the result until the worker has been waited for.
    fn confine(cmd: &mut Command, name: &str, spec: &spindle_core::sandbox::Spec) -> Confined;
    /// In the worker, before it touches a user file: restrict this process to `spec`
    /// (Linux: Landlock, seccomp, no_new_privs). Irreversible.
    fn sandbox_self(spec: &spindle_core::sandbox::Spec) -> SelfReport;
    /// Office programs installed (Windows: Word/Excel/PowerPoint COM registrations and
    /// LibreOffice's registry path; Linux: `soffice` in the distro folders). A few registry
    /// reads or stats; see [`office`] for the cached, overridable result.
    fn detect_office() -> spindle_core::OfficeInstall;
}

/// One entry per sandbox layer: its name and `Ok(state)` if active, `Err(why)` if missing.
pub type SelfReport = Vec<(&'static str, Result<String, String>)>;

/// See [`Platform::sandbox_self`].
pub fn sandbox_self(spec: &spindle_core::sandbox::Spec) -> SelfReport {
    Os::sandbox_self(spec)
}

/// Whether the process `pid` is one of `workers` or was started by one (its parent chain, and
/// on Linux a worker's cgroup, which also catches re-parented children). The helper refuses
/// IPC from such processes: a compromised worker must not queue or cancel jobs.
pub fn is_worker_process(pid: u32, workers: &std::collections::HashSet<u32>) -> bool {
    if workers.contains(&pid) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if cgroup::in_worker_group(pid) {
            return true;
        }
        let mut p = pid;
        for _ in 0..64 {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) else { break };
            // `pid (comm) state ppid ...`; comm may contain spaces and parentheses.
            let Some(ppid) = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1))
            else {
                break;
            };
            let Ok(ppid) = ppid.parse::<u32>() else { break };
            if ppid <= 1 {
                break;
            }
            if workers.contains(&ppid) {
                return true;
            }
            p = ppid;
        }
    }
    false
}

/// The kernel's Landlock ABI version (Linux; 0 = none or another OS).
pub fn landlock_abi() -> i32 {
    #[cfg(target_os = "linux")]
    return confine_self::kernel_abi();
    #[cfg(not(target_os = "linux"))]
    0
}

/// Whether this process may send a signal to `pid` (Unix `kill(pid, 0)`; sandbox tests).
pub fn can_signal(pid: u32) -> bool {
    #[cfg(unix)]
    // SAFETY: signal 0 only checks permission; nothing is delivered.
    return unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Detail of a layer turned off by `SPINDLE_SANDBOX_FORCE_MISSING`.
pub const FORCED_MISSING: &str = "forced missing (SPINDLE_SANDBOX_FORCE_MISSING)";

/// Debug builds: `SPINDLE_SANDBOX_FORCE_MISSING=landlock,seccomp,cgroups,...` makes those layers
/// act as if this machine lacked them, so tests can check the fallback. Release: never.
pub fn forced_missing(layer: &str) -> bool {
    cfg!(debug_assertions)
        && std::env::var("SPINDLE_SANDBOX_FORCE_MISSING")
            .is_ok_and(|v| v.split(',').any(|l| l.trim() == layer || l.trim() == "all"))
}

/// A worker's OS limits, held while it runs; afterwards [`Confined::limit_hit`] says whether
/// the OS stopped it for one.
#[derive(Debug, Default)]
pub struct Confined {
    #[cfg(target_os = "linux")]
    group: Option<cgroup::WorkerGroup>,
    #[cfg(windows)]
    job: Option<win_sandbox::Job>,
}

/// A limit the OS stopped a worker for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitHit {
    Memory,
    CpuTime,
}

impl Confined {
    /// Call right after spawning the command given to [`confine`], with the child's PID.
    /// Windows: the worker was started suspended; it joins its Job Object, then runs (if
    /// joining fails it runs without the job's limits and the error is returned). Elsewhere
    /// the limits are already in place: nothing to do.
    pub fn started(&mut self, pid: Option<u32>) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            let r = match pid {
                Some(pid) => job.attach(pid).map_err(|e| e.to_string()),
                None => Err("worker exited before joining its Job Object".into()),
            };
            if r.is_err() {
                self.job = None;
            }
            return r;
        }
        let _ = pid;
        Ok(())
    }

    /// Hold the process `pid`, started on the worker's behalf (Office, started by COM rather
    /// than as a child), to the same limits; it is killed with the worker's job. Windows
    /// only; elsewhere nothing to do (the Office host is Windows-only).
    pub fn adopt(&self, pid: u32) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            return job.adopt(pid).map_err(|e| e.to_string());
        }
        let _ = pid;
        Err("no Job Object to add it to".into())
    }

    /// Checked after the worker exited with `status`.
    pub fn limit_hit(&self, status: &std::process::ExitStatus) -> Option<LimitHit> {
        #[cfg(target_os = "linux")]
        if self.group.as_ref().is_some_and(cgroup::WorkerGroup::oom_killed) {
            return Some(LimitHit::Memory);
        }
        #[cfg(windows)]
        if let Some(hit) = self.job.as_ref().and_then(win_sandbox::Job::limit_hit) {
            return Some(hit);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if status.signal() == Some(libc::SIGXCPU) {
                return Some(LimitHit::CpuTime);
            }
        }
        let _ = status;
        None
    }

    /// The worker is in its own memory-limited group.
    pub fn has_memory_limit(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.group.is_some();
        #[cfg(windows)]
        return self.job.is_some();
        #[cfg(not(any(target_os = "linux", windows)))]
        false
    }
}

/// See [`Platform::sandbox_setup`].
pub fn sandbox_setup() -> Result<(), String> {
    if forced_missing(setup_layer_name()) {
        return Err(FORCED_MISSING.into());
    }
    Os::sandbox_setup()
}

/// What `spindle info` shows for the helper-side layers: the cgroup tree on Linux (after
/// [`sandbox_setup`]), the Job Object on Windows.
pub fn setup_layer_name() -> &'static str {
    if cfg!(windows) { "job_object" } else { "cgroups" }
}

/// See [`Platform::confine`].
pub fn confine(cmd: &mut Command, name: &str, spec: &spindle_core::sandbox::Spec) -> Confined {
    if cfg!(windows) && forced_missing(setup_layer_name()) {
        return Confined::default();
    }
    Os::confine(cmd, name, spec)
}

/// Let the sandboxed worker write `path`, which the helper just created for it (the job's
/// `.part` file or staging folder, its scratch). Windows: a Low integrity label (the worker
/// runs at Low). Elsewhere nothing: Landlock rules come from the job spec. On failure the
/// worker notices and stays at Medium integrity.
pub fn label_for_worker(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    return win_sandbox::label_low(path);
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}

/// Undo [`label_for_worker`] on `path` and everything the worker made in it, before the
/// output is committed (Windows; best effort, no-op elsewhere).
pub fn unlabel_after_worker(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    return win_sandbox::clear_label(path);
    #[cfg(not(windows))]
    {
        let _ = path;
        Ok(())
    }
}

/// Naming rules of the filesystem on this OS.
pub const PATH_RULES: PathRules = if cfg!(windows) { PathRules::WINDOWS } else { PathRules::UNIX };

/// Office programs Spindle may use: [`Platform::detect_office`], narrowed by `SPINDLE_OFFICE`
/// (`auto` | `msoffice` | `libreoffice` | `none`: tests, and forcing LibreOffice on Windows).
/// Debug builds with `SPINDLE_STATE_DIR` (test mode) default to `none`, so results don't
/// depend on what the machine has installed; Office tests set `SPINDLE_OFFICE`.
/// Detected once per process, so a helper re-checks at start.
pub fn office() -> &'static OfficeInstall {
    static OFFICE: std::sync::OnceLock<OfficeInstall> = std::sync::OnceLock::new();
    OFFICE.get_or_init(|| {
        let test_mode = cfg!(debug_assertions) && std::env::var_os("SPINDLE_STATE_DIR").is_some();
        let choice = match std::env::var("SPINDLE_OFFICE") {
            Ok(v) => OfficeChoice::parse(&v).unwrap_or_default(),
            Err(_) if test_mode => OfficeChoice::None,
            Err(_) => OfficeChoice::Auto,
        };
        if choice == OfficeChoice::None {
            return OfficeInstall::default();
        }
        Os::detect_office().restricted(choice)
    })
}

/// Optional engines present on this machine (what the target matrix may offer).
pub fn capabilities() -> Capabilities {
    office().capabilities()
}

/// The program a COM `LocalServer32` command line starts, if that file exists:
/// `"C:\Program Files\...\WINWORD.EXE" /Automation` or the same unquoted (spaces and all).
pub fn com_server_exists(command: &str) -> bool {
    com_server_path(command).is_some_and(|p| p.is_file())
}

fn com_server_path(command: &str) -> Option<PathBuf> {
    let c = command.trim();
    if let Some(rest) = c.strip_prefix('"') {
        return rest.split('"').next().filter(|p| !p.is_empty()).map(PathBuf::from);
    }
    let end = c.to_ascii_lowercase().find(".exe")? + 4;
    Some(PathBuf::from(&c[..end]))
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

/// Physical RAM. `None` where unknown.
pub fn total_memory() -> Option<u64> {
    Os::total_memory()
}

/// Debug builds with `SPINDLE_STATE_DIR` set (every test) keep config and Downloads inside
/// it too, so tests never read the user's settings or write to their Downloads.
fn test_dir(sub: &str) -> Option<PathBuf> {
    if cfg!(debug_assertions) {
        std::env::var_os("SPINDLE_STATE_DIR").map(|d| PathBuf::from(d).join(sub))
    } else {
        None
    }
}

/// Per-user state folder for history and logs (`CLAUDE.md`): `SPINDLE_STATE_DIR` if set,
/// else `$XDG_STATE_HOME/spindle` or `~/.local/state/spindle` (Windows: `%LOCALAPPDATA%\Spindle`).
pub fn state_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SPINDLE_STATE_DIR") {
        return Some(PathBuf::from(p));
    }
    Os::state_base()
}

/// Per-user config folder (`settings.json`): `SPINDLE_CONFIG_DIR` if set, else
/// `$XDG_CONFIG_HOME/spindle` or `~/.config/spindle` (Windows: `%APPDATA%\Spindle`).
pub fn config_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SPINDLE_CONFIG_DIR") {
        return Some(PathBuf::from(p));
    }
    test_dir("config").or_else(Os::config_base)
}

/// The settings file and what it says: defaults when it doesn't exist; defaults plus the
/// reason when it can't be read or parsed.
pub fn load_settings() -> (spindle_core::settings::Settings, Option<String>) {
    load_settings_in(config_dir().as_deref())
}

/// `load_settings` from `dir`'s `settings.json` (`None`: defaults). The app passes its own
/// folder (tests: a temp dir, never the user's).
pub fn load_settings_in(dir: Option<&Path>) -> (spindle_core::settings::Settings, Option<String>) {
    use spindle_core::settings::Settings;
    let Some(path) = dir.map(|d| d.join("settings.json")) else {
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

/// Write the settings file atomically (temp file, fsync, rename over), keeping keys this
/// version doesn't know. The app is the only writer; the helper re-reads it on
/// `reload_settings`.
pub fn save_settings(s: &spindle_core::settings::Settings) -> std::io::Result<PathBuf> {
    let dir = config_dir().ok_or_else(|| std::io::Error::other("no config folder"))?;
    save_settings_in(&dir, s)
}

/// `save_settings` into `dir` (created if needed).
pub fn save_settings_in(dir: &Path, s: &spindle_core::settings::Settings) -> std::io::Result<PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let path = dir.join("settings.json");
    let existing = std::fs::read_to_string(&path).ok();
    let text = s.merged_into(existing.as_deref());
    let tmp = dir.join("settings.json.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    // Rename over the old file (atomic on both OSes: Windows MoveFileEx REPLACE_EXISTING).
    std::fs::rename(&tmp, &path)?;
    Ok(path)
}

/// The user's Downloads folder (`CLAUDE.md`: outputs go to `Downloads/Spindle/` when the
/// source folder can't be written). `SPINDLE_DOWNLOADS_DIR` overrides.
pub fn downloads_dir() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("SPINDLE_DOWNLOADS_DIR") {
        return Some(PathBuf::from(p));
    }
    test_dir("Downloads").or_else(Os::downloads_base)
}

/// Where the helper listens. `SPINDLE_SOCKET` overrides (tests, several sessions).
/// This program's path on disk, for starting it again (helper, `--sandbox-check`) or writing
/// it into the file-manager menu. After an upgrade replaced the running binary (`dnf upgrade`
/// with the app open), Linux reports `<path> (deleted)`: the new binary at `<path>` is meant.
pub fn own_exe() -> std::io::Result<PathBuf> {
    std::env::current_exe().map(live_exe)
}

fn live_exe(exe: PathBuf) -> PathBuf {
    if cfg!(target_os = "linux")
        && let Some(live) = exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")).map(PathBuf::from)
        && live.is_file()
    {
        return live;
    }
    exe
}

#[cfg(all(test, target_os = "linux"))]
mod own_exe_tests {
    use super::*;

    #[test]
    fn a_replaced_binary_means_the_new_one_at_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("spindle");
        let gone = PathBuf::from(format!("{} (deleted)", exe.display()));
        // Uninstalled (nothing at the path): keep what the kernel said.
        assert_eq!(live_exe(gone.clone()), gone);
        std::fs::write(&exe, b"new").unwrap();
        assert_eq!(live_exe(gone), exe);
        assert_eq!(live_exe(exe.clone()), exe);
    }
}

pub fn ipc_endpoint() -> std::io::Result<PathBuf> {
    if let Some(p) = std::env::var_os("SPINDLE_SOCKET") {
        return Ok(PathBuf::from(p));
    }
    Os::ipc_endpoint()
}

/// Where the desktop app listens for a second launch's paths (single instance): next to the
/// helper's endpoint, so `SPINDLE_SOCKET` isolates it too. `spindle.sock` -> `spindle-app.sock`,
/// `\\.\pipe\spindle-<user>` -> `\\.\pipe\spindle-<user>-app`.
pub fn app_endpoint() -> std::io::Result<PathBuf> {
    Ok(app_endpoint_for(&ipc_endpoint()?))
}

fn app_endpoint_for(helper: &Path) -> PathBuf {
    let mut name = helper.file_name().unwrap_or_default().to_os_string();
    let s = name.to_string_lossy();
    if let Some(stem) = s.strip_suffix(".sock") {
        name = format!("{stem}-app.sock").into();
    } else {
        name.push("-app");
    }
    helper.with_file_name(name)
}

/// The name to listen/connect on for `endpoint`. Windows only takes `\\.\pipe\...` names, so
/// any other path (tests set `SPINDLE_SOCKET` to a temp file) becomes a pipe named after a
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
    PathBuf::from(format!(r"{PIPE_PREFIX}spindle-path-{hash:016x}"))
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

/// Wait up to `timeout` for the process `pid` to end; true if it did (or was never there).
/// Blocking: call off the async threads.
pub fn wait_process(pid: u32, timeout: std::time::Duration) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
        // SAFETY: plain open/wait/close of a process handle.
        unsafe {
            let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if h.is_null() {
                return true;
            }
            let r = WaitForSingleObject(h, timeout.as_millis().min(u32::MAX as u128 - 1) as u32);
            CloseHandle(h);
            r != WAIT_TIMEOUT
        }
    }
    #[cfg(unix)]
    {
        let end = std::time::Instant::now() + timeout;
        // SAFETY: kill(pid, 0) only checks existence.
        while unsafe { libc::kill(pid as libc::pid_t, 0) } == 0 {
            if std::time::Instant::now() >= end {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        true
    }
}

/// Kill the process `pid` at once (the Office a killed Office host started, when it couldn't
/// be put in the host's Job Object). Errors are ignored: it may be gone already.
pub fn kill_process(pid: u32) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
        // SAFETY: plain open/terminate/close of a process handle.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                CloseHandle(h);
            }
        }
    }
    #[cfg(unix)]
    // SAFETY: plain kill(2).
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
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
    fn com_server_command_lines() {
        use std::path::PathBuf;
        let p = |c: &str| super::com_server_path(c);
        let word = r"C:\Program Files\Microsoft Office\Root\Office16\WINWORD.EXE";
        assert_eq!(p(&format!("{word} /Automation")), Some(PathBuf::from(word)), "unquoted, spaces");
        assert_eq!(p(&format!("\"{word}\" /Automation")), Some(PathBuf::from(word)));
        assert_eq!(p(r"C:\x\excel.exe"), Some(PathBuf::from(r"C:\x\excel.exe")));
        assert_eq!(p("rundll32 something"), None);
        assert_eq!(p("\"\" /x"), None);
        assert!(!super::com_server_exists(r"C:\Spindle-missing\WINWORD.EXE /Automation"));
    }

    #[test]
    fn app_endpoint_sits_next_to_the_helpers() {
        use std::path::Path;
        let a = super::app_endpoint_for(Path::new("/run/user/1000/spindle.sock"));
        assert_eq!(a, Path::new("/run/user/1000/spindle-app.sock"));
        let a = super::app_endpoint_for(Path::new(r"\\.\pipe\spindle-deepesh"));
        assert!(a.to_string_lossy().ends_with(r"\spindle-deepesh-app"), "{a:?}");
        let a = super::app_endpoint_for(Path::new("/tmp/t/sock"));
        assert_eq!(a, Path::new("/tmp/t/sock-app"));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn available_memory_is_reported() {
        assert!(super::available_memory().unwrap() > 64 * 1024 * 1024);
        assert!(super::total_memory().unwrap() >= super::available_memory().unwrap());
    }

    /// A process started by a worker (here: a grandchild of this test process, standing in
    /// for the worker) counts as the worker; an unrelated process doesn't.
    #[test]
    #[cfg(target_os = "linux")]
    fn worker_descendants_are_recognised() {
        use std::io::BufRead;
        let mut sh = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 3 & echo $!; wait"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(sh.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();
        let me = std::collections::HashSet::from([std::process::id()]);
        assert!(super::is_worker_process(grandchild, &me));
        assert!(super::is_worker_process(std::process::id(), &me));
        assert!(!super::is_worker_process(1, &me));
        assert!(!super::is_worker_process(grandchild, &std::collections::HashSet::from([999_999])));
        let _ = sh.kill();
        let _ = sh.wait();
    }

    /// RLIMIT_CPU stops a busy process (SIGXCPU) and is reported as the CPU-time limit.
    #[test]
    #[cfg(target_os = "linux")]
    fn cpu_limit_stops_a_busy_worker() {
        let spec = spindle_core::sandbox::Spec { cpu_secs: 1, ..Default::default() };
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", "while :; do :; done"]);
        let confined = super::confine(&mut cmd, "cpu-test", &spec);
        let start = std::time::Instant::now();
        let status = cmd.status().unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(confined.limit_hit(&status), Some(super::LimitHit::CpuTime), "{status:?}");
    }

    #[test]
    fn free_space_of_temp_dir() {
        let free = super::free_space(&std::env::temp_dir()).expect("the OS reports the temp dir's space");
        assert!(free > 0);
        assert!(super::free_space(std::path::Path::new("/definitely/not/here")).is_none());
    }
}
