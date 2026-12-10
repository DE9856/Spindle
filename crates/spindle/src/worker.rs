//! `spindle --worker`: runs exactly one job and exits.
//!
//! stdin: one `WorkerJob` JSON line. stdout: protocol NDJSON only (`progress`, `needs`,
//! `done` | `failed`); logs go to stderr. Outputs go only into `options.output`, the `.part`
//! file or staging folder the helper created; `done.output` points into it and the helper
//! commits it. Exit 0 = done, 1 = failed cleanly, anything else
//! (panic, abort, signal) = crash. A heartbeat `progress` every 5 s lets the helper tell a
//! slow job from a hung one. Phase 4 sandboxes this process.

use crate::jobs::{self, ExtractMode, Failure};
use crate::report::{Reporter, emit};
use spindle_core::protocol::{HelperMsg, JobId, JobSpec, JobState, Op, WirePath, WorkerJob, from_line};
use spindle_core::{ArchiveKind, ErrorCode, Format};
use std::io::BufRead;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

/// Heartbeat interval; the helper declares a worker dead after 60 s of silence.
pub const HEARTBEAT: Duration = Duration::from_secs(5);

/// Debug builds: `SPINDLE_HEARTBEAT_MS` shortens the heartbeat for tests.
fn heartbeat() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("SPINDLE_HEARTBEAT_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    HEARTBEAT
}

/// Debug builds only: `SPINDLE_WORKER_TEST=panic|abort|hang|exit3|panic-once:<marker>|slow|alloc:<MB>`
/// simulates broken or slow workers for the helper's tests. Release builds ignore it.
fn test_hook() {
    #[cfg(debug_assertions)]
    match std::env::var("SPINDLE_WORKER_TEST").as_deref() {
        Ok("panic") => panic!("SPINDLE_WORKER_TEST=panic"),
        Ok("abort") => std::process::abort(),
        Ok("hang") => loop {
            std::thread::sleep(Duration::from_secs(3600)); // silent: no heartbeat either
        },
        Ok("exit3") => std::process::exit(3),
        // Touch this much memory, then run normally (memory limit tests).
        Ok(v) if v.starts_with("alloc:") => {
            let mb: usize = v["alloc:".len()..].parse().unwrap_or(0);
            let block = vec![1u8; mb << 20];
            std::hint::black_box(&block);
        }
        Ok(v) if v.starts_with("panic-once:") => {
            // First run creates the marker and crashes; the retry finds it and runs normally.
            let marker = std::path::Path::new(&v["panic-once:".len()..]);
            if std::fs::OpenOptions::new().write(true).create_new(true).open(marker).is_ok() {
                panic!("SPINDLE_WORKER_TEST=panic-once (first attempt)");
            }
        }
        _ => {}
    }
}

/// Debug builds only: `SPINDLE_WORKER_TEST=scratch-once:<marker>` checks the helper's scratch
/// handling. First run: leave a file in `TMPDIR` and crash. Retry: exit 3 (another crash, so
/// the job fails) unless `TMPDIR` is the spec's scratch, it was emptied, and the spec names
/// the `.part` and a memory limit.
fn scratch_hook(job: &JobSpec) {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("SPINDLE_WORKER_TEST")
        && let Some(marker) = v.strip_prefix("scratch-once:")
    {
        let tmp = std::env::var_os("TMPDIR").map(PathBuf::from).unwrap_or_default();
        let junk = tmp.join("left-by-attempt-1");
        if std::fs::OpenOptions::new().write(true).create_new(true).open(marker).is_ok() {
            std::fs::write(&junk, b"x").expect("scratch is writable");
            panic!("SPINDLE_WORKER_TEST=scratch-once (first attempt)");
        }
        let spec: spindle_core::sandbox::Spec = job
            .options
            .get("sandbox")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let ok = spec.scratch.as_ref().map(|s| s.0.as_path()) == Some(tmp.as_path())
            && tmp.is_dir()
            && !junk.exists()
            && spec.writes.first().map(|w| w.0.clone()) == option_path(job, "output")
            && spec.memory_bytes > 0
            && spec.cpu_secs > 0;
        if !ok {
            eprintln!("scratch-once: bad retry state: TMPDIR={tmp:?} spec={spec:?}");
            std::process::exit(3);
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = job;
}

/// Restrict this process before it touches a user file. The spec is the helper's
/// `options.sandbox`; a worker started by hand (tests) gets one built from the job: read
/// the inputs, write the reserved output. Debug builds skip it with `SPINDLE_NO_SANDBOX=1`.
fn sandbox(job: &JobSpec) {
    if cfg!(debug_assertions) && std::env::var_os("SPINDLE_NO_SANDBOX").is_some() {
        eprintln!("spindle worker: sandbox off (SPINDLE_NO_SANDBOX)");
        return;
    }
    let spec = job
        .options
        .get("sandbox")
        .and_then(|v| serde_json::from_value::<spindle_core::sandbox::Spec>(v.clone()).ok())
        .unwrap_or_else(|| spindle_core::sandbox::Spec {
            reads: job.inputs.clone(),
            writes: option_path(job, "output").map(WirePath).into_iter().collect(),
            ..Default::default()
        });
    for (layer, state) in spindle_platform::sandbox_self(&spec) {
        if let Err(e) = state {
            eprintln!("spindle worker: sandbox layer {layer} missing: {e}");
        }
    }
}

/// Debug builds only: `SPINDLE_WORKER_TEST=escape:<dir>` tries, from inside the sandbox, to
/// write `<dir>/escaped`, read `<dir>/secret`, open an IPv4 socket, run `/bin/true`, connect
/// to the UNIX socket `<dir>/sock` (like the helper's), signal the parent and, for a staging
/// folder output, write through a symlink planted in it. Prints one `escape: ...` line to
/// stderr with what happened; the job then runs normally.
fn escape_hook(job: &JobSpec) {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("SPINDLE_WORKER_TEST")
        && let Some(dir) = v.strip_prefix("escape:")
    {
        let dir = std::path::Path::new(dir);
        let verdict = |ok: bool| if ok { "allowed" } else { "denied" };
        let write = std::fs::write(dir.join("escaped"), b"x").is_ok();
        let read = std::fs::read(dir.join("secret")).is_ok();
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").is_ok();
        #[cfg(unix)]
        let exec = std::process::Command::new("/bin/true").status().is_ok();
        #[cfg(windows)]
        let exec = std::process::Command::new("cmd.exe").args(["/C", "exit 0"]).status().is_ok();
        #[cfg(unix)]
        let (unix, signal) = (
            verdict(std::os::unix::net::UnixStream::connect(dir.join("sock")).is_ok()),
            verdict(spindle_platform::can_signal(std::os::unix::process::parent_id())),
        );
        // No UNIX socket stands in for the helper here, and no signals.
        #[cfg(not(unix))]
        let (unix, signal) = ("n/a", "n/a");
        let through = match option_path(job, "output").filter(|p| p.is_dir()) {
            #[cfg(unix)]
            Some(staging) => {
                let link = staging.join("planted-link");
                let _ = std::os::unix::fs::symlink(dir, &link);
                let r = std::fs::write(link.join("through"), b"x").is_ok();
                let _ = std::fs::remove_file(&link);
                verdict(r)
            }
            _ => "n/a",
        };
        eprintln!(
            "escape: write={} read={} socket={} exec={} unix={} signal={} through={through} landlock_abi={}",
            verdict(write),
            verdict(read),
            verdict(socket),
            verdict(exec),
            unix,
            signal,
            spindle_platform::landlock_abi(),
        );
    }
    #[cfg(not(debug_assertions))]
    let _ = job;
}

/// Debug builds only: `SPINDLE_WORKER_TEST=ipc:<socket>` connects to that IPC endpoint (UNIX
/// socket; Windows: the named pipe a `SPINDLE_SOCKET` path maps to) from inside the sandbox
/// (as a compromised worker would, to the helper), sends `hello` + `status`, and prints
/// `ipc: answered|refused|unreachable`. Answered = exit 3 (the job then fails), so a helper
/// that talks to its own workers is caught.
fn ipc_hook() {
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("SPINDLE_WORKER_TEST")
        && let Some(path) = v.strip_prefix("ipc:")
    {
        use std::io::{BufRead, Write};
        const HELLO: &[u8] = b"{\"type\":\"hello\",\"proto\":1,\"client\":\"cli\"}\n{\"type\":\"status\"}\n";
        #[cfg(unix)]
        let verdict = match std::os::unix::net::UnixStream::connect(path) {
            Err(_) => "unreachable",
            Ok(mut s) => {
                let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = s.write_all(HELLO);
                let mut line = String::new();
                match std::io::BufReader::new(s).read_line(&mut line) {
                    Ok(n) if n > 0 => "answered",
                    _ => "refused",
                }
            }
        };
        // Pipe reads have no timeout: read on a thread, give up after 3 s.
        #[cfg(windows)]
        let verdict = match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(spindle_platform::ipc_name(std::path::Path::new(path)))
        {
            Err(_) => "unreachable",
            Ok(mut s) => {
                let _ = s.write_all(HELLO);
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let mut line = String::new();
                    let _ =
                        tx.send(matches!(std::io::BufReader::new(s).read_line(&mut line), Ok(n) if n > 0));
                });
                match rx.recv_timeout(Duration::from_secs(3)) {
                    Ok(true) => "answered",
                    _ => "refused",
                }
            }
        };
        eprintln!("ipc: {verdict}");
        if verdict == "answered" {
            std::process::exit(3);
        }
    }
}

/// `slow`: pause 2 s on the first progress report, i.e. after the `.part` exists.
fn test_slow() -> bool {
    cfg!(debug_assertions) && std::env::var("SPINDLE_WORKER_TEST").as_deref() == Ok("slow")
}

fn option_str<'a>(job: &'a JobSpec, key: &str) -> Option<&'a str> {
    job.options.get(key).and_then(|v| v.as_str())
}

/// A path option (`into`): a string, or the lossless `WirePath` form.
fn option_path(job: &JobSpec, key: &str) -> Option<PathBuf> {
    job.options.get(key).and_then(|v| serde_json::from_value::<WirePath>(v.clone()).ok()).map(|p| p.0)
}

/// Job options handed to the engines as they are.
const ENGINE_OPTIONS: &[&str] = &["gpu_encoder", "reencode", "quality"];

/// Settings the helper put into the job (extraction caps, engine options).
fn job_env(job: &JobSpec) -> jobs::JobEnv {
    jobs::JobEnv {
        caps: job
            .options
            .get("caps")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default(),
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

/// The `.part` the helper reserved for this job's output.
fn output(job: &JobSpec) -> Result<PathBuf, Failure> {
    option_path(job, "output")
        .ok_or_else(|| Failure::new(ErrorCode::PathError, "no output reserved for this job"))
}

fn run_job(job: &JobSpec, progress: &mut dyn spindle_engines::Progress) -> Result<jobs::Done, Failure> {
    let target = job.target.as_deref().unwrap_or("");
    let env = job_env(job);
    match job.op {
        Op::Convert => {
            let to = Format::from_name(target).ok_or_else(|| {
                Failure::new(ErrorCode::UnsupportedFormat, format!("unknown target `{target}`"))
            })?;
            let input = single_input(job)?;
            jobs::convert(&input, to, &output(job)?, &env, progress)
        }
        Op::Extract => {
            let mode = if option_str(job, "mode") == Some("folder") {
                ExtractMode::Folder
            } else {
                ExtractMode::Smart
            };
            let input = single_input(job)?;
            let staging = output(job)?;
            // SIGTERM (helper cancel) stops between entries and keeps finished files.
            spindle_platform::catch_terminate();
            let cancel = Some(&spindle_platform::TERMINATE);
            jobs::extract(&input, &staging, mode, option_str(job, "password"), cancel, &env, progress)
        }
        Op::Compress => {
            let kind = ArchiveKind::from_name(target).ok_or_else(|| {
                Failure::new(ErrorCode::UnsupportedFormat, format!("can't create `{target}`"))
            })?;
            let inputs: Vec<PathBuf> = job.inputs.iter().map(|p| p.0.clone()).collect();
            if inputs.is_empty() {
                return Err(Failure::new(ErrorCode::PathError, "nothing to compress"));
            }
            jobs::compress(&inputs, kind, &output(job)?, &job_env(job), progress)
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
        emit(&HelperMsg::error(format!("worker: reading stdin: {e}")));
        return ExitCode::from(2);
    }
    let wj: WorkerJob = match from_line(&line) {
        Ok(j) => j,
        Err(e) => {
            emit(&HelperMsg::error(format!("worker: bad job: {e}")));
            return ExitCode::from(2);
        }
    };
    let id: JobId = wj.job_id;
    if wj.job.options.get("probe_only").and_then(|v| v.as_bool()) == Some(true) {
        sandbox(&wj.job);
        return probe_only(&wj.job, id);
    }
    // From the helper: stdin stays open while we run, and its EOF means "stop".
    if std::env::var_os("SPINDLE_STOP_ON_EOF").is_some() {
        spindle_platform::stop_on_eof();
    }
    // The hooks write test markers outside the sandbox: before it.
    test_hook();
    scratch_hook(&wj.job);
    sandbox(&wj.job);
    escape_hook(&wj.job);
    ipc_hook();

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
