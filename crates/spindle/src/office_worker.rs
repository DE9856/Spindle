//! `spindle --worker --office <word|excel|powerpoint>`: the Office host (`PLAN.md` step 6).
//!
//! Long-lived, one per Office app: jobs arrive one at a time on stdin (one `WorkerJob` line
//! each), and the same `progress` / `done` / `failed` lines go to stdout. Office starts with
//! the first job (then one `office_started` note) and quits when stdin closes: the helper
//! closes it after `office_idle_s` without jobs, or when it exits.
//!
//! Not sandboxed like a worker: COM can't start Office at low integrity. The helper's Job
//! Object holds the host and the Office it started (memory limit, killed together); Office
//! opens only a scratch copy of the input, read-only, macros off. If Office dies mid-job the
//! host exits as a crash (no `failed` line), so the helper retries once with a fresh Office.

use crate::jobs::{Done, Failure};
use crate::report::{Reporter, emit};
use spindle_core::protocol::{
    HelperMsg, JobId, JobSpec, JobState, OfficeNote, OfficeStarted, WirePath, WorkerJob, from_line,
};
use spindle_core::{DocGroup, ErrorCode, Format, OfficeApp};
use spindle_engines::office::{Session, is_encrypted_ooxml, save_format};
use std::io::{BufRead, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Exit code for "Office went away": the helper sees a crash and retries the job.
const OFFICE_GONE: u8 = 3;

pub fn run(name: Option<&str>) -> ExitCode {
    let Some(app) = name.and_then(OfficeApp::from_arg).filter(|a| OfficeApp::MS.contains(a)) else {
        eprintln!("usage: spindle --worker --office word|excel|powerpoint");
        return ExitCode::from(2);
    };
    // The job running now and its last percent, for the heartbeat (the helper calls a host
    // silent for 60 s dead; opening a big document can take longer than that).
    let current: Arc<Mutex<Option<(JobId, f32)>>> = Arc::new(Mutex::new(None));
    {
        let current = current.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(crate::worker::HEARTBEAT);
                let now = *current.lock().unwrap_or_else(|p| p.into_inner());
                if let Some((id, p)) = now {
                    emit(&HelperMsg::Progress {
                        job_id: id,
                        state: JobState::Running,
                        percent: Some(p),
                        speed: None,
                        eta_s: None,
                    });
                }
            }
        });
    }
    let rep = Reporter { json: true };
    let mut session: Option<Session> = None;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let wj: WorkerJob = match from_line(&line) {
            Ok(j) => j,
            Err(e) => {
                emit(&HelperMsg::error(format!("office host: bad job: {e}")));
                continue;
            }
        };
        let id = wj.job_id;
        let set = |p: Option<f32>| *current.lock().unwrap_or_else(|e| e.into_inner()) = p.map(|p| (id, p));
        set(Some(0.0));
        emit(&HelperMsg::Progress {
            job_id: id,
            state: JobState::Running,
            percent: Some(0.0),
            speed: None,
            eta_s: None,
        });
        let mut report = rep.progress(id);
        let mut progress = |p: f32| {
            set(Some(p));
            report(p);
        };
        let label = wj.job.inputs.first().map(|p| p.0.clone()).unwrap_or_default();
        let result = run_job(app, &mut session, &wj.job, &mut progress);
        set(None);
        match result {
            Ok(done) => rep.done(id, &label, &done),
            Err(f) if f.code == ErrorCode::WorkerCrash => {
                eprintln!("office host: {}", f.detail);
                return ExitCode::from(OFFICE_GONE);
            }
            Err(f) => rep.failed(id, &label, &f),
        }
    }
    if let Some(s) = session {
        s.quit();
    }
    ExitCode::SUCCESS
}

fn option_path(job: &JobSpec, key: &str) -> Option<PathBuf> {
    job.options.get(key).and_then(|v| serde_json::from_value::<WirePath>(v.clone()).ok()).map(|p| p.0)
}

fn scratch_dir(job: &JobSpec) -> Option<PathBuf> {
    let spec: spindle_core::sandbox::Spec =
        serde_json::from_value(job.options.get("sandbox")?.clone()).ok()?;
    spec.scratch.map(|s| s.0)
}

fn run_job(
    app: OfficeApp,
    session: &mut Option<Session>,
    job: &JobSpec,
    progress: &mut dyn FnMut(f32),
) -> Result<Done, Failure> {
    let start = Instant::now();
    let target = job.target.as_deref().and_then(Format::from_name).ok_or_else(|| {
        Failure::new(
            ErrorCode::UnsupportedFormat,
            format!("unknown target `{}`", job.target.as_deref().unwrap_or("")),
        )
    })?;
    let input = match job.inputs.as_slice() {
        [one] => one.0.clone(),
        other => {
            return Err(Failure::new(ErrorCode::PathError, format!("expected 1 input, got {}", other.len())));
        }
    };
    let part =
        option_path(job, "output").ok_or_else(|| Failure::new(ErrorCode::PathError, "no output reserved"))?;
    let scratch = scratch_dir(job).ok_or_else(|| Failure::new(ErrorCode::PathError, "no scratch folder"))?;
    // Detected by content, like every job; the extension Office sees comes from that.
    let mut opened = crate::jobs::open_input(&input)?;
    let from = opened.detected.format;
    if DocGroup::of(from).map(DocGroup::ms_app) != Some(app) || save_format(app, target).is_none() {
        return Err(Failure::new(
            ErrorCode::UnsupportedFormat,
            format!("{} can't convert {} -> {}", app.label(), from.ext(), target.ext()),
        ));
    }
    let mut head = [0u8; 8];
    let n = opened.file.read(&mut head)?;
    if is_encrypted_ooxml(from, &head[..n]) {
        return Err(Failure::new(ErrorCode::PasswordRequired, "encrypted document"));
    }
    opened.file.rewind()?;
    // Office opens a copy in scratch (never the source), named so it knows the format.
    let copy = scratch.join(format!("input.{}", from.ext()));
    {
        let mut to = std::fs::File::create(&copy)?;
        std::io::copy(&mut opened.file, &mut to)?;
    }
    drop(opened);
    if session.is_none() {
        let s = Session::start(app).map_err(|e| Failure::new(e.code, e.detail))?;
        let note = OfficeNote { office_started: OfficeStarted { pid: s.pid(), owned: s.owned() } };
        println!("{}", serde_json::to_string(&note).expect("serializable"));
        let _ = std::io::stdout().flush();
        *session = Some(s);
    }
    kill_once_hook(session.as_ref());
    progress(10.0);
    let out = scratch.join(format!("output.{}", target.ext()));
    let converted = session.as_mut().expect("started above").convert(&copy, target, &out);
    let _ = std::fs::remove_file(&copy);
    if let Err(e) = converted {
        let _ = std::fs::remove_file(&out);
        if e.code == ErrorCode::WorkerCrash {
            *session = None; // gone; don't Quit it
        }
        return Err(Failure::new(e.code, e.detail));
    }
    progress(90.0);
    let out_bytes = copy_into(&out, &part)?;
    let _ = std::fs::remove_file(&out);
    progress(100.0);
    Ok(Done {
        output: part,
        method: format!("{} (Microsoft Office)", app.label()),
        in_bytes: std::fs::metadata(&input).map(|m| m.len()).unwrap_or(0),
        out_bytes,
        duration: start.elapsed(),
        gpu_failed: None,
    })
}

/// Debug builds only: `SPINDLE_WORKER_TEST=office-kill-once:<marker>` kills the Office we
/// started, once (the marker file records it), as if it crashed mid-job: the helper must
/// retry with a fresh Office (`tests/office`).
fn kill_once_hook(session: Option<&Session>) {
    if !cfg!(debug_assertions) {
        return;
    }
    let Ok(v) = std::env::var("SPINDLE_WORKER_TEST") else { return };
    let Some(marker) = v.strip_prefix("office-kill-once:") else { return };
    if Path::new(marker).exists() {
        return;
    }
    let _ = std::fs::write(marker, b"killed");
    if let Some(pid) = session.filter(|s| s.owned()).and_then(Session::pid) {
        spindle_platform::kill_process(pid);
        spindle_platform::wait_process(pid, std::time::Duration::from_secs(10));
    }
}

/// Copy Office's output into the `.part` the helper reserved (kept, so its label and the
/// helper's bookkeeping stay as they were).
fn copy_into(from: &Path, part: &Path) -> Result<u64, Failure> {
    let mut src = std::fs::File::open(from)
        .map_err(|e| Failure::new(ErrorCode::CorruptFile, format!("Office wrote no output: {e}")))?;
    let mut dst = std::fs::OpenOptions::new().write(true).truncate(true).open(part)?;
    let n = std::io::copy(&mut src, &mut dst)?;
    dst.sync_all()?;
    Ok(n)
}
