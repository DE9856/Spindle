//! `khepri --worker`: runs exactly one job and exits.
//!
//! stdin: one `WorkerJob` JSON line. stdout: protocol NDJSON only (`progress`, `partial`,
//! `done` | `failed`); logs go to stderr. Exit 0 = done, 1 = failed cleanly, anything else
//! (panic, abort, signal) = crash. A heartbeat `progress` every 5 s lets the helper tell a
//! slow job from a hung one. Phase 4 sandboxes this process.

use crate::jobs::{self, ExtractMode, Failure};
use crate::report::{Reporter, emit};
use khepri_core::protocol::{HelperMsg, JobId, JobSpec, JobState, Op, WirePath, WorkerJob, from_line};
use khepri_core::{ArchiveKind, ErrorCode, Format};
use std::io::BufRead;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

/// Heartbeat interval; the helper declares a worker dead after 60 s of silence.
pub const HEARTBEAT: Duration = Duration::from_secs(5);

/// Debug builds: `KHEPRI_HEARTBEAT_MS` shortens the heartbeat for tests.
fn heartbeat() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("KHEPRI_HEARTBEAT_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    HEARTBEAT
}

/// Debug builds only: `KHEPRI_WORKER_TEST=panic|abort|hang|exit3|panic-once:<marker>|slow`
/// simulates broken or slow workers for the helper's tests. Release builds ignore it.
fn test_hook() {
    #[cfg(debug_assertions)]
    match std::env::var("KHEPRI_WORKER_TEST").as_deref() {
        Ok("panic") => panic!("KHEPRI_WORKER_TEST=panic"),
        Ok("abort") => std::process::abort(),
        Ok("hang") => loop {
            std::thread::sleep(Duration::from_secs(3600)); // silent: no heartbeat either
        },
        Ok("exit3") => std::process::exit(3),
        Ok(v) if v.starts_with("panic-once:") => {
            // First run creates the marker and crashes; the retry finds it and runs normally.
            let marker = std::path::Path::new(&v["panic-once:".len()..]);
            if std::fs::OpenOptions::new().write(true).create_new(true).open(marker).is_ok() {
                panic!("KHEPRI_WORKER_TEST=panic-once (first attempt)");
            }
        }
        _ => {}
    }
}

/// `slow`: pause 2 s on the first progress report, i.e. after the `.part` exists.
fn test_slow() -> bool {
    cfg!(debug_assertions) && std::env::var("KHEPRI_WORKER_TEST").as_deref() == Ok("slow")
}

fn option_str<'a>(job: &'a JobSpec, key: &str) -> Option<&'a str> {
    job.options.get(key).and_then(|v| v.as_str())
}

/// A path option (`into`): a string, or the lossless `WirePath` form.
fn option_path(job: &JobSpec, key: &str) -> Option<PathBuf> {
    job.options.get(key).and_then(|v| serde_json::from_value::<WirePath>(v.clone()).ok()).map(|p| p.0)
}

/// Job options handed to the engines as they are.
const ENGINE_OPTIONS: &[&str] = &["gpu_encoder", "reencode"];

/// Settings the helper put into the job (extraction caps, Downloads fallback, engine options).
fn job_env(job: &JobSpec) -> jobs::JobEnv {
    jobs::JobEnv {
        caps: job
            .options
            .get("caps")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
        fallback: option_path(job, "fallback"),
        engine: job
            .options
            .iter()
            .filter(|(k, _)| ENGINE_OPTIONS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    }
}

fn single_input(job: &JobSpec) -> Result<PathBuf, Failure> {
    match job.inputs.as_slice() {
        [one] => Ok(one.0.clone()),
        other => Err(Failure::new(ErrorCode::PathError, format!("expected 1 input, got {}", other.len()))),
    }
}

fn run_job(job: &JobSpec, progress: &mut dyn khepri_engines::Progress) -> Result<jobs::Done, Failure> {
    let target = job.target.as_deref().unwrap_or("");
    let env = job_env(job);
    match job.op {
        Op::Convert => {
            let to = Format::from_name(target).ok_or_else(|| {
                Failure::new(ErrorCode::UnsupportedFormat, format!("unknown target `{target}`"))
            })?;
            jobs::convert(&single_input(job)?, to, option_path(job, "into").as_deref(), &env, progress)
        }
        Op::Extract => {
            let mode = if option_str(job, "mode") == Some("folder") {
                ExtractMode::Folder
            } else {
                ExtractMode::Smart
            };
            let into = option_path(job, "into");
            // SIGTERM (helper cancel) stops between entries and keeps finished files.
            khepri_platform::catch_terminate();
            let cancel = Some(&khepri_platform::TERMINATE);
            jobs::extract(
                &single_input(job)?,
                into.as_deref(),
                mode,
                option_str(job, "password"),
                cancel,
                &env,
                progress,
            )
        }
        Op::Compress => {
            let kind = ArchiveKind::from_name(target).ok_or_else(|| {
                Failure::new(ErrorCode::UnsupportedFormat, format!("can't create `{target}`"))
            })?;
            let inputs: Vec<PathBuf> = job.inputs.iter().map(|p| p.0.clone()).collect();
            if inputs.is_empty() {
                return Err(Failure::new(ErrorCode::PathError, "nothing to compress"));
            }
            jobs::compress(&inputs, kind, &env, progress)
        }
        Op::Tool => Err(Failure::new(ErrorCode::UnsupportedFormat, "tools arrive in phase 8")),
    }
}

/// `options.probe_only`: plan the conversion, reply with one `needs` (or `failed`) line.
/// Runs before the test hooks: they count real attempts.
fn probe_only(job: &JobSpec, id: JobId) -> ExitCode {
    let target = job.target.as_deref().unwrap_or("");
    let result = Format::from_name(target)
        .ok_or_else(|| Failure::new(ErrorCode::UnsupportedFormat, format!("unknown target `{target}`")))
        .and_then(|to| jobs::plan(&single_input(job)?, to, &job_env(job)));
    match result {
        Ok(p) => {
            emit(&HelperMsg::Needs {
                job_id: id,
                encode: p.encode_video,
                duration_s: p.duration_s,
                out_bytes: p.out_bytes,
            });
            ExitCode::SUCCESS
        }
        Err(f) => {
            emit(&HelperMsg::failed(id, f.code, Some(f.detail)));
            ExitCode::FAILURE
        }
    }
}

pub fn run() -> ExitCode {
    let mut line = String::new();
    if let Err(e) = std::io::stdin().lock().read_line(&mut line) {
        emit(&HelperMsg::Error { message: format!("worker: reading stdin: {e}") });
        return ExitCode::from(2);
    }
    let wj: WorkerJob = match from_line(&line) {
        Ok(j) => j,
        Err(e) => {
            emit(&HelperMsg::Error { message: format!("worker: bad job: {e}") });
            return ExitCode::from(2);
        }
    };
    let id: JobId = wj.job_id;
    if wj.job.options.get("probe_only").and_then(|v| v.as_bool()) == Some(true) {
        return probe_only(&wj.job, id);
    }
    // From the helper: stdin stays open while we run, and its EOF means "stop".
    if std::env::var_os("KHEPRI_STOP_ON_EOF").is_some() {
        khepri_platform::stop_on_eof();
    }
    test_hook();

    crate::output::on_partial(move |p| emit(&HelperMsg::Partial { job_id: id, path: p.into() }));

    // Last reported percent (f32 bits), shared with the heartbeat thread.
    let last = Arc::new(AtomicU32::new(0f32.to_bits()));
    let finished = Arc::new(AtomicBool::new(false));
    {
        let (last, finished) = (last.clone(), finished.clone());
        std::thread::spawn(move || {
            let every = heartbeat();
            loop {
                std::thread::sleep(every);
                if finished.load(Ordering::Relaxed) {
                    return;
                }
                let p = f32::from_bits(last.load(Ordering::Relaxed));
                emit(&HelperMsg::Progress {
                    job_id: id,
                    state: JobState::Running,
                    percent: Some(p),
                    speed: None,
                    eta_s: None,
                });
            }
        });
    }

    let rep = Reporter { json: true };
    emit(&HelperMsg::Progress {
        job_id: id,
        state: JobState::Running,
        percent: Some(0.0),
        speed: None,
        eta_s: None,
    });
    let mut slow = test_slow();
    let mut report = rep.progress(id);
    let mut progress = |p: f32| {
        last.store(p.to_bits(), Ordering::Relaxed);
        report(p);
        if std::mem::take(&mut slow) {
            std::thread::sleep(Duration::from_secs(2));
        }
    };
    let label = wj.job.inputs.first().map(|p| p.0.clone()).unwrap_or_default();
    let result = run_job(&wj.job, &mut progress);
    finished.store(true, Ordering::Relaxed);
    match result {
        Ok(done) => {
            rep.done(id, &label, &done);
            ExitCode::SUCCESS
        }
        Err(f) => {
            rep.failed(id, &label, &f);
            ExitCode::FAILURE
        }
    }
}
