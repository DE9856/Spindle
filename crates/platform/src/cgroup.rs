//! cgroup v2 limits for workers (Linux; CLAUDE.md "Worker sandbox": memory via a systemd user
//! scope, not RLIMIT_AS, which breaks GPU drivers).
//!
//! Once per helper ([`setup`]): ask the user's systemd for a transient scope with
//! `Delegate=yes` holding the helper (one D-Bus call), move the helper into a `helper/` leaf
//! (cgroup v2: no processes in a cgroup whose controllers are handed down), and enable the
//! memory + pids controllers below. Per worker ([`WorkerGroup`]): a `w-<name>` child with
//! `memory.max`, no swap, whole-group OOM kill and `pids.max`; the worker joins it before
//! `exec`, so nothing it runs escapes the limit. Reading `memory.events` afterwards tells an
//! out-of-memory kill from a crash.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const CGROUP_FS: &str = "/sys/fs/cgroup";
/// Threads count as tasks: FFmpeg + libvips use about one per core; this only stops runaways.
const PIDS_MAX: u32 = 1024;

static TREE: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// Set up the delegated scope (first call; later calls return the first result).
pub fn setup() -> Result<(), String> {
    TREE.get_or_init(delegate).as_ref().map(|_| ()).map_err(Clone::clone)
}

/// Our cgroup, from `/proc/self/cgroup` (`0::/user.slice/...`).
fn own_cgroup() -> io::Result<PathBuf> {
    let text = std::fs::read_to_string("/proc/self/cgroup")?;
    let rel = text
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .ok_or_else(|| io::Error::other("no cgroup v2 entry in /proc/self/cgroup"))?;
    Ok(Path::new(CGROUP_FS).join(rel.trim_start_matches('/')))
}

fn write(path: &Path, value: &str) -> Result<(), String> {
    std::fs::write(path, value).map_err(|e| format!("{}: {e}", path.display()))
}

fn delegate() -> Result<PathBuf, String> {
    let pid = std::process::id();
    let unit = format!("app-spindle-helper-{pid}.scope");
    start_scope(&unit, pid)?;
    // systemd moves us when its job runs: wait for it.
    let deadline = Instant::now() + Duration::from_secs(3);
    let root = loop {
        let now = own_cgroup().map_err(|e| e.to_string())?;
        if now.file_name().is_some_and(|n| n == unit.as_str()) {
            break now;
        }
        if Instant::now() > deadline {
            return Err(format!("systemd did not move the helper into {unit} (still in {})", now.display()));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let controllers = std::fs::read_to_string(root.join("cgroup.controllers")).unwrap_or_default();
    for c in ["memory", "pids"] {
        if !controllers.split_whitespace().any(|x| x == c) {
            return Err(format!("cgroup controller `{c}` not delegated (have: {})", controllers.trim()));
        }
    }
    let leaf = root.join("helper");
    std::fs::create_dir(&leaf).map_err(|e| format!("{}: {e}", leaf.display()))?;
    write(&leaf.join("cgroup.procs"), &pid.to_string())?;
    write(&root.join("cgroup.subtree_control"), "+memory +pids")?;
    Ok(root)
}

/// `StartTransientUnit(name, "fail", [PIDs, Delegate, ...], [])` on the user's systemd.
fn start_scope(unit: &str, pid: u32) -> Result<(), String> {
    use zbus::Variant as Value;
    zbus::block_on(async {
        let c = zbus::Connection::session().await?;
        let props: Vec<(&str, Value<'_>)> = vec![
            ("Description", Value::from("Spindle helper and its workers")),
            ("PIDs", Value::from(vec![pid])),
            ("Delegate", Value::from(true)),
            ("CollectMode", Value::from("inactive-or-failed")),
        ];
        let aux: Vec<(&str, Vec<(&str, Value<'_>)>)> = Vec::new();
        c.call_method(
            Some("org.freedesktop.systemd1"),
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            "StartTransientUnit",
            &(unit, "fail", props, aux),
        )
        .await?;
        Ok::<(), zbus::Error>(())
    })
    .map_err(|e| format!("systemd StartTransientUnit: {e}"))
}

/// One worker's cgroup. Dropping it removes the (by then empty) cgroup.
#[derive(Debug)]
pub struct WorkerGroup {
    dir: PathBuf,
    /// `<dir>/cgroup.procs`, ready for `pre_exec` (no allocation after fork).
    procs: CString,
}

impl WorkerGroup {
    /// A new cgroup `w-<name>` under the delegated scope with these limits; `None` if
    /// [`setup`] failed or the cgroup can't be made (the job then runs without it).
    pub fn new(name: &str, memory_bytes: u64) -> Option<WorkerGroup> {
        let root = TREE.get()?.as_ref().ok()?;
        let dir = root.join(format!("w-{name}"));
        let made = (|| -> Result<(), String> {
            std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            if memory_bytes > 0 {
                write(&dir.join("memory.max"), &memory_bytes.to_string())?;
                write(&dir.join("memory.swap.max"), "0")?;
                write(&dir.join("memory.oom.group"), "1")?;
            }
            write(&dir.join("pids.max"), &PIDS_MAX.to_string())
        })();
        if let Err(e) = made {
            eprintln!("spindle helper: worker cgroup: {e}; running without it");
            let _ = std::fs::remove_dir(&dir);
            return None;
        }
        let procs = CString::new(dir.join("cgroup.procs").as_os_str().as_bytes()).ok()?;
        Some(WorkerGroup { dir, procs })
    }

    /// Its `cgroup.procs`, for [`join_from_child`].
    pub fn procs(&self) -> CString {
        self.procs.clone()
    }

    /// The kernel killed the worker for going over `memory.max`.
    pub fn oom_killed(&self) -> bool {
        let events = std::fs::read_to_string(self.dir.join("memory.events")).unwrap_or_default();
        events
            .lines()
            .filter_map(|l| l.strip_prefix("oom_kill "))
            .any(|n| n.trim().parse::<u64>().unwrap_or(0) > 0)
    }
}

/// In the forked child before `exec`: move this process into the cgroup whose `cgroup.procs`
/// is `procs`. Only async-signal-safe calls (open/write/close).
pub fn join_from_child(procs: &CString) -> io::Result<()> {
    // SAFETY: a valid NUL-terminated path; the fd is closed before returning.
    unsafe {
        let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // "0" = the writing process.
        let n = libc::write(fd, b"0".as_ptr().cast(), 1);
        let err = io::Error::last_os_error();
        libc::close(fd);
        if n != 1 {
            return Err(err);
        }
    }
    Ok(())
}

impl Drop for WorkerGroup {
    fn drop(&mut self) {
        // The worker has been waited for; anything it forked dies with its group.
        let _ = std::fs::write(self.dir.join("cgroup.kill"), "1");
        // The group can still be "populated" for a moment.
        for _ in 0..50 {
            match std::fs::remove_dir(&self.dir) {
                Ok(()) => return,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return,
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        eprintln!("spindle helper: could not remove {}", self.dir.display());
    }
}

/// `pid` sits in a worker cgroup (`.../w-<name>`) of this helper's scope: a worker, or
/// something it forked, even after being re-parented.
pub fn in_worker_group(pid: u32) -> bool {
    let Some(Ok(root)) = TREE.get() else { return false };
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/cgroup")) else { return false };
    let Some(rel) = text.lines().find_map(|l| l.strip_prefix("0::")) else { return false };
    let path = Path::new(CGROUP_FS).join(rel.trim_start_matches('/'));
    path.strip_prefix(root)
        .ok()
        .and_then(|r| r.components().next())
        .is_some_and(|c| c.as_os_str().to_string_lossy().starts_with("w-"))
}

/// In the forked child before `exec`: `RLIMIT_CPU` (SIGXCPU at `secs`, SIGKILL 5 s later).
pub fn limit_cpu_from_child(secs: u64) -> io::Result<()> {
    let lim =
        libc::rlimit { rlim_cur: secs as libc::rlim_t, rlim_max: secs.saturating_add(5) as libc::rlim_t };
    // SAFETY: valid pointer to a local struct.
    if unsafe { libc::setrlimit(libc::RLIMIT_CPU, &lim) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
