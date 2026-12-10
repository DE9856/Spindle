//! The worker sandboxes itself (Linux; CLAUDE.md "Worker sandbox"), right after reading its
//! job and before touching any user file or starting a thread:
//! - Landlock: read the job's inputs, system libraries and config, the binary's own folder,
//!   GPU devices and the bits of `/proc` and `/sys` that libraries read; write only the
//!   `.part` / staging folder and scratch. TCP bind/connect, abstract UNIX sockets and
//!   signals to processes outside the sandbox are denied too.
//! - seccomp (denylist, EPERM): no `execve`, no IPv4/IPv6/raw sockets, no ptrace, mount,
//!   namespaces, BPF, perf, keyrings or io_uring.
//! - `PR_SET_NO_NEW_PRIVS`.
//!
//! A denylist, not an allowlist: GPU drivers make ioctl-heavy calls an allowlist would keep
//! breaking. Each layer reports whether it is active; a missing one never stops the job.

use landlock::{
    ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, RestrictSelfAttr, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope, path_beneath_rules,
};
use spindle_core::sandbox::Spec;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The newest Landlock ABI we ask for; older kernels get what they support (best effort).
const ABI_WANTED: ABI = ABI::V10;

/// Read-only system locations (those that exist are added).
const SYSTEM_READ: &[&str] = &[
    "/usr",
    "/lib",
    "/lib64",
    "/etc",
    "/opt",
    // Libraries ask the kernel and drivers: CPU count, memory, NVIDIA/DRM device info.
    "/sys",
    "/proc/self",
    "/proc/thread-self",
    "/proc/meminfo",
    "/proc/cpuinfo",
    "/proc/stat",
    "/proc/sys",
    "/proc/devices",
    "/proc/driver",
];

/// Devices opened read-write (with ioctl): plain ones, DRM render nodes, NVIDIA.
const DEVICES: &[&str] = &["/dev/null", "/dev/zero", "/dev/full", "/dev/random", "/dev/urandom", "/dev/dri"];

/// Folders of every file mapped into this process (its shared libraries), so rpath builds,
/// AppImages and unusual library locations keep working for libraries loaded later.
fn mapped_dirs() -> BTreeSet<PathBuf> {
    let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
    maps.lines()
        .filter_map(|l| l.split_whitespace().nth(5))
        .filter(|p| p.starts_with('/'))
        .filter_map(|p| Path::new(p).parent().map(Path::to_path_buf))
        .collect()
}

/// User font folders (read): SVG and text rendering look there.
fn font_dirs() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return Vec::new() };
    [".local/share/fonts", ".fonts", ".config/fontconfig", ".cache/fontconfig"]
        .iter()
        .map(|d| home.join(d))
        .collect()
}

fn nvidia_devices() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir("/dev")
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("nvidia"))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

fn existing(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    paths.into_iter().filter(|p| p.exists()).collect()
}

/// The kernel's Landlock ABI version (0: none). What it can enforce grows with it: 4 adds
/// TCP, 5 device ioctl, 6 abstract-socket and signal scoping, 9 pathname UNIX sockets.
pub fn kernel_abi() -> i32 {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
    // SAFETY: the documented version query: null attr, size 0, flag VERSION.
    let v = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    v.max(0) as i32
}

fn landlock(spec: &Spec) -> Result<String, String> {
    let abi = ABI_WANTED;
    let read = AccessFs::from_read(abi);
    let all = AccessFs::from_all(abi);
    // ReadDir: libdrm lists `/dev/dri` to find render nodes.
    let device = AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev | AccessFs::ReadDir;

    let mut reads: Vec<PathBuf> = SYSTEM_READ.iter().map(PathBuf::from).collect();
    if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
        reads.push(dir);
    }
    reads.extend(mapped_dirs());
    reads.extend(font_dirs());
    reads.extend(spec.reads.iter().map(|p| p.0.clone()));
    let mut devices: Vec<PathBuf> = DEVICES.iter().map(PathBuf::from).collect();
    devices.extend(nvidia_devices());
    let mut writes: Vec<PathBuf> = spec.writes.iter().map(|p| p.0.clone()).collect();
    writes.extend(spec.scratch.iter().map(|p| p.0.clone()));

    let status = Ruleset::default()
        .set_compatibility(CompatLevel::BestEffort)
        .handle_access(all)
        .and_then(|r| r.handle_access(AccessNet::from_all(abi)))
        .and_then(|r| r.scope(Scope::from_all(abi)))
        .and_then(|r| r.create())
        .and_then(|r| r.add_rules(path_beneath_rules(existing(reads), read)))
        .and_then(|r| r.add_rules(path_beneath_rules(existing(devices), device)))
        // `path_beneath_rules` keeps only the file rights for a file (the `.part`).
        .and_then(|r| r.add_rules(path_beneath_rules(existing(writes), all)))
        .and_then(|r| r.all_threads(true))
        .and_then(|r| r.restrict_self())
        .map_err(|e| e.to_string())?;
    let abi = kernel_abi();
    match status.ruleset {
        RulesetStatus::FullyEnforced => Ok(format!("fully enforced (ABI {abi})")),
        RulesetStatus::PartiallyEnforced => Ok(format!("partially enforced (kernel ABI {abi})")),
        RulesetStatus::NotEnforced => Err("not supported by this kernel".into()),
    }
}

fn seccomp() -> Result<(), String> {
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule,
    };
    use std::collections::BTreeMap;
    let mut rules: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for nr in [
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
    ] {
        rules.insert(nr, Vec::new()); // no conditions: always denied
    }
    let family = |af: i32| {
        SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Eq, af as u64)
            .and_then(|c| SeccompRule::new(vec![c]))
    };
    let sockets = [libc::AF_INET, libc::AF_INET6, libc::AF_PACKET]
        .into_iter()
        .map(family)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    rules.insert(libc::SYS_socket, sockets.clone());
    rules.insert(libc::SYS_socketpair, sockets);
    let arch = std::env::consts::ARCH.try_into().map_err(|e: seccompiler::BackendError| e.to_string())?;
    let filter =
        SeccompFilter::new(rules, SeccompAction::Allow, SeccompAction::Errno(libc::EPERM as u32), arch)
            .map_err(|e| e.to_string())?;
    let program: BpfProgram = filter.try_into().map_err(|e: seccompiler::BackendError| e.to_string())?;
    seccompiler::apply_filter_all_threads(&program).map_err(|e| e.to_string())
}

fn no_new_privs() -> Result<(), String> {
    // SAFETY: plain prctl with integer arguments.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Apply every layer to this process (irreversible), except those `skip` names (tests).
pub fn sandbox_self(spec: &Spec, skip: impl Fn(&str) -> bool) -> crate::SelfReport {
    let layer = |name: &'static str, apply: &dyn Fn() -> Result<String, String>| {
        (name, if skip(name) { Err(crate::FORCED_MISSING.into()) } else { apply() })
    };
    // First: seccomp needs it (unprivileged), and Landlock sets it too.
    let nnp = layer("no_new_privs", &|| no_new_privs().map(|()| "set".to_owned()));
    let landlock = layer("landlock", &|| landlock(spec));
    let seccomp = layer("seccomp", &|| seccomp().map(|()| "denylist active".to_owned()));
    vec![nnp, landlock, seccomp]
}
