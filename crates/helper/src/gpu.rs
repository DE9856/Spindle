//! GPU encoder report for this machine (CLAUDE.md "GPU encoders"): cached in
//! `<state>/gpu.json`, probed again when the GPUs, their drivers or the Khepri binary change.
//! The probe itself runs in a child process (`khepri --gpu-probe`), so a broken driver that
//! crashes or hangs costs that process, never the helper.

use khepri_core::gpu::{EncoderProbe, GpuReport};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A probe running longer than this is killed (a hung driver); no GPU encoders are used.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// What the cache is keyed on: the GPUs + drivers, and the binary (a new build may have
/// other encoders).
pub fn fingerprint(exe: &Path) -> String {
    let bin = std::fs::metadata(exe)
        .map(|m| {
            let mtime = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            format!("{} {}", m.len(), mtime.map_or(0, |d| d.as_secs()))
        })
        .unwrap_or_default();
    format!("{}\nkhepri {bin}", khepri_platform::gpu_fingerprint())
}

/// The cached report if it matches this machine, else a fresh probe (written to `cache`).
/// `reprobe` ignores the cache. Blocks for up to [`PROBE_TIMEOUT`].
pub fn report(exe: &Path, cache: Option<&Path>, reprobe: bool) -> GpuReport {
    let fp = fingerprint(exe);
    if !reprobe
        && let Some(r) = cache
            .and_then(|c| std::fs::read(c).ok())
            .and_then(|b| serde_json::from_slice::<GpuReport>(&b).ok())
            .filter(|r| r.fingerprint == fp)
    {
        return r;
    }
    let report = match run_probe(exe, PROBE_TIMEOUT) {
        Ok(encoders) => GpuReport { fingerprint: fp, encoders, error: None },
        Err(e) => GpuReport { fingerprint: fp, encoders: Vec::new(), error: Some(e) },
    };
    if let Some(c) = cache {
        save(c, &report);
    }
    report
}

/// Write via `.part` + rename, so a reader never sees half a file.
fn save(path: &Path, report: &GpuReport) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let part = path.with_extension("json.part");
    let json = serde_json::to_vec_pretty(report).expect("serializable");
    if std::fs::write(&part, json).is_ok() && std::fs::rename(&part, path).is_err() {
        let _ = std::fs::remove_file(&part);
    }
}

/// `<exe> --gpu-probe`: one JSON array of [`EncoderProbe`] on stdout, exit 0.
fn run_probe(exe: &Path, timeout: Duration) -> Result<Vec<EncoderProbe>, String> {
    let mut cmd = Command::new(exe);
    cmd.arg("--gpu-probe").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    khepri_platform::hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("start probe: {e}"))?;
    // The output is a few KB: read it on a thread so a full pipe can't stall the child.
    let mut stdout = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut out);
        out
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("probe timed out after {} s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("probe: {e}")),
        }
    };
    let out = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("probe failed ({status})"));
    }
    serde_json::from_slice(&out).map_err(|e| format!("probe output: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_includes_the_binary() {
        let exe = std::env::current_exe().unwrap();
        let f = fingerprint(&exe);
        let len = std::fs::metadata(&exe).unwrap().len();
        assert!(f.lines().last().unwrap().starts_with(&format!("khepri {len} ")), "{f}");
    }

    #[test]
    fn failed_probe_is_cached_with_its_error() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("gpu.json");
        // Not an executable: the probe can't start.
        let exe = dir.path().join("missing-khepri");
        let r = report(&exe, Some(&cache), false);
        assert!(r.encoders.is_empty() && r.error.as_deref().unwrap().starts_with("start probe"), "{r:?}");
        let cached: GpuReport = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        assert_eq!(cached, r);
        // Same fingerprint: served from the cache (an edited cache proves it).
        let mut edited = cached.clone();
        edited.error = Some("edited".into());
        save(&cache, &edited);
        assert_eq!(report(&exe, Some(&cache), false).error.as_deref(), Some("edited"));
        assert_ne!(report(&exe, Some(&cache), true).error.as_deref(), Some("edited"));
    }
}
