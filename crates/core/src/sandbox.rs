//! What a worker may touch (CLAUDE.md "Worker sandbox"). The helper builds one [`Spec`] per job
//! and sends it in `options.sandbox`; the platform layer enforces it (Linux: cgroup memory,
//! RLIMIT_CPU, Landlock; Windows: Job Object, low integrity). Pure data, no OS code.

use crate::protocol::WirePath;
use serde::{Deserialize, Serialize};

pub const MB: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Spec {
    /// Read-only: the job's inputs (files, or folders read beneath for compress).
    pub reads: Vec<WirePath>,
    /// Writable: the output `.part` file or staging folder the helper created.
    pub writes: Vec<WirePath>,
    /// Writable: the job's own scratch folder (`<state>/scratch/<job_id>`), also `TMPDIR`.
    pub scratch: Option<WirePath>,
    /// Memory limit for the worker process; 0 = none.
    pub memory_bytes: u64,
    /// CPU-time limit (all threads); 0 = none. A backstop: the helper's wall-clock timeout
    /// normally stops a job first.
    pub cpu_secs: u64,
    /// Processes allowed besides the worker (Windows Job Object). 0 for workers: they may
    /// start nothing. The Office host's job also holds the Office it starts.
    pub extra_processes: u32,
}

/// One sandbox layer as `spindle info` shows it (`spindle --sandbox-check` output).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layer {
    /// `cgroups`, `no_new_privs`, `landlock`, `seccomp`, `job_object`, ...
    pub layer: String,
    pub active: bool,
    /// The state when active (e.g. "fully enforced"), else why it is missing.
    pub detail: String,
}

impl Layer {
    pub fn from_result(layer: &str, r: &Result<String, String>) -> Layer {
        match r {
            Ok(d) => Layer { layer: layer.into(), active: true, detail: d.clone() },
            Err(e) => Layer { layer: layer.into(), active: false, detail: e.clone() },
        }
    }
}

/// Memory cap for one worker: the setting, but never more than half the machine's RAM.
pub fn memory_cap(setting_mb: u64, total_ram: Option<u64>) -> u64 {
    let want = setting_mb.saturating_mul(MB);
    match total_ram {
        Some(t) if t > 0 => want.min(t / 2),
        _ => want,
    }
}

/// CPU-time cap: the job's wall-clock timeout with every core busy.
pub fn cpu_cap(timeout_secs: u64, cores: usize) -> u64 {
    timeout_secs.saturating_mul(cores.max(1) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn caps() {
        assert_eq!(memory_cap(2048, Some(16 * 1024 * MB)), 2048 * MB);
        assert_eq!(memory_cap(4096, Some(4 * 1024 * MB)), 2048 * MB, "at most half the RAM");
        assert_eq!(memory_cap(2048, None), 2048 * MB);
        assert_eq!(cpu_cap(120, 8), 960);
        assert_eq!(cpu_cap(120, 0), 120);
    }

    #[test]
    fn round_trip_and_defaults() {
        let s = Spec {
            reads: vec![PathBuf::from("/in/a.png").into()],
            writes: vec![PathBuf::from("/in/a.jpg.part").into()],
            scratch: Some(PathBuf::from("/state/scratch/01J").into()),
            memory_bytes: 2048 * MB,
            cpu_secs: 960,
            extra_processes: 16,
        };
        let back: Spec = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        assert_eq!(serde_json::from_str::<Spec>("{}").unwrap(), Spec::default());
    }
}
