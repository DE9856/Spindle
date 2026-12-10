//! Printing job results: one human line per file, or protocol NDJSON with `--json`.

use crate::jobs::{Done, Failure};
use spindle_core::protocol::{HelperMsg, JobId, JobState, to_line};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone, Copy)]
pub struct Reporter {
    pub json: bool,
}

pub fn emit(msg: &HelperMsg) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(to_line(msg).as_bytes());
    let _ = out.flush();
}

fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1000.0 && unit < UNITS.len() - 1 {
        v /= 1000.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[unit]) }
}

impl Reporter {
    /// Progress callback for one job (silent in human mode for now).
    pub fn progress(self, job_id: JobId) -> impl FnMut(f32) {
        move |p| {
            if self.json {
                emit(&HelperMsg::Progress {
                    job_id,
                    state: JobState::Running,
                    percent: Some(p),
                    speed: None,
                    eta_s: None,
                });
            }
        }
    }

    pub fn done(self, job_id: JobId, input: &Path, d: &Done) {
        if self.json {
            emit(&HelperMsg::Done {
                job_id,
                output: d.output.as_path().into(),
                duration_ms: d.duration.as_millis() as u64,
                in_bytes: d.in_bytes,
                out_bytes: d.out_bytes,
                method: d.method.clone(),
                gpu_failed: d.gpu_failed.clone(),
            });
        } else {
            println!(
                "{} -> {}  ({}, {}, {} ms)",
                input.display(),
                d.output.display(),
                size(d.out_bytes),
                d.method,
                d.duration.as_millis()
            );
        }
    }

    pub fn failed(self, job_id: JobId, input: &Path, f: &Failure) {
        if self.json {
            emit(&HelperMsg::failed(job_id, f.code, Some(f.detail.clone())));
        } else {
            eprintln!("{}: {} ({})", input.display(), f.code.sentence(), f.detail);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sizes() {
        assert_eq!(super::size(512), "512 B");
        assert_eq!(super::size(1_500), "1.5 KB");
        assert_eq!(super::size(2_300_000_000), "2.3 GB");
    }
}
