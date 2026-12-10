//! CLI commands that go through the helper (`CLAUDE.md`: one path for menus, app and CLI).
//!
//! convert/extract/compress: connect (starting the helper if needed), subscribe, enqueue with
//! a tag, then follow our jobs' events until each is done or failed. Ctrl+C cancels our jobs
//! and waits for them to stop; a second Ctrl+C exits at once. `--no-wait` / `enqueue` returns
//! as soon as the helper accepted the jobs. `enqueue` speaks as the menu, so the helper
//! notifies when the batch ends; CLI jobs never notify.

use crate::jobs::{Done, Failure};
use crate::report::{Reporter, emit};
use spindle_core::ErrorCode;
use spindle_core::protocol::{ClientKind, ClientMsg, HelperMsg, JobId, JobSpec};
use spindle_helper::client::Client;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()
}

fn exit_err(e: impl std::fmt::Display) -> ExitCode {
    eprintln!("spindle: {e}");
    ExitCode::FAILURE
}

/// Paths sent to the helper must not depend on our working directory.
pub fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Show `p` relative to the working directory when it is inside it.
fn display(p: &Path) -> PathBuf {
    std::env::current_dir()
        .ok()
        .and_then(|cwd| p.strip_prefix(&cwd).ok().map(Path::to_path_buf))
        .unwrap_or_else(|| p.to_path_buf())
}

async fn connect(start: bool, kind: ClientKind) -> std::io::Result<Client> {
    let endpoint = spindle_platform::ipc_endpoint()?;
    if start {
        let exe = std::env::current_exe()?;
        Client::connect_or_start(&endpoint, &exe, kind).await
    } else {
        Client::connect(&endpoint, kind).await
    }
}

/// How `run` follows its jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// CLI, printing each result until all are done.
    Wait,
    /// CLI, returning once queued (`--no-wait`). Silent: no notifications either.
    NoWait,
    /// `spindle enqueue` from a file-manager menu: returns once queued; the helper notifies.
    Menu,
}

impl Mode {
    pub fn cli(no_wait: bool) -> Mode {
        if no_wait { Mode::NoWait } else { Mode::Wait }
    }
}

/// Run `specs` through the helper. `labels[i]` names job i in output (ids come back in
/// request order: one per input for convert/extract, one per compress).
pub fn run(rep: Reporter, specs: Vec<JobSpec>, labels: Vec<PathBuf>, mode: Mode) -> ExitCode {
    let wait = mode == Mode::Wait;
    let kind = if mode == Mode::Menu { ClientKind::Menu } else { ClientKind::Cli };
    // From a menu nobody reads stderr: say it in a notification too.
    let exit_err = |e: &dyn std::fmt::Display| {
        if mode == Mode::Menu {
            let n = spindle_core::notice::not_queued(&e.to_string());
            crate::helper::notify_config().send(n, true);
        }
        exit_err(e)
    };
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => return exit_err(&e),
    };
    rt.block_on(async move {
        let mut c = match connect(true, kind).await {
            Ok(c) => c,
            Err(e) => return exit_err(&format!("can't reach the helper: {e}")),
        };
        let tag = JobId::new().to_string();
        let send = async {
            if wait {
                // Before enqueueing, so no event of a fast job can be missed.
                c.send(&ClientMsg::Subscribe).await?;
            }
            c.send(&ClientMsg::Enqueue { jobs: specs, tag: Some(tag.clone()) }).await
        };
        if let Err(e) = send.await {
            return exit_err(&format!("helper: {e}"));
        }
        // Events for our jobs may arrive before our `accepted` (we already subscribed).
        let mut early = Vec::new();
        let (ids, inputs) = loop {
            match c.recv().await {
                Ok(Some(HelperMsg::Accepted { job_ids, tag: Some(t), inputs })) if t == tag => {
                    break (job_ids, inputs);
                }
                Ok(Some(HelperMsg::Error { message, .. })) => return exit_err(&message),
                Ok(Some(other)) => early.push(other),
                Ok(None) => return exit_err(&"helper closed the connection"),
                Err(e) => return exit_err(&format!("helper: {e}")),
            }
        };
        if !wait {
            if rep.json {
                emit(&HelperMsg::Accepted { job_ids: ids, tag: None, inputs });
            } else {
                println!("Queued {} job(s).", ids.len());
            }
            return ExitCode::SUCCESS;
        }
        // Folder jobs expand in the helper: name each job by the file it got.
        let labels: Vec<PathBuf> = if inputs.len() == ids.len() {
            let given = |i: usize| labels.get(i).filter(|l| absolute(l) == inputs[i].0).cloned();
            (0..inputs.len()).map(|i| given(i).unwrap_or_else(|| display(&inputs[i].0))).collect()
        } else {
            labels
        };
        let label = |i: usize| labels.get(i).or(labels.first()).cloned().unwrap_or_default();
        let mut left: BTreeMap<JobId, PathBuf> = ids.iter().enumerate().map(|(i, id)| (*id, label(i))).collect();
        let mut failed = false;
        let mut cancelling = false;
        let handle = |m: HelperMsg, left: &mut BTreeMap<JobId, PathBuf>, failed: &mut bool| match m {
            HelperMsg::Progress { job_id, .. } if left.contains_key(&job_id) => {
                if rep.json {
                    emit(&m);
                }
            }
            HelperMsg::Done { job_id, output, duration_ms, in_bytes, out_bytes, method, gpu_failed } => {
                if let Some(input) = left.remove(&job_id) {
                    let output = if rep.json { output.0 } else { display(&output.0) };
                    let done = Done {
                        output,
                        method,
                        in_bytes,
                        out_bytes,
                        duration: Duration::from_millis(duration_ms),
                        gpu_failed,
                    };
                    rep.done(job_id, &input, &done);
                }
            }
            HelperMsg::Failed { job_id, code, detail, .. } => {
                if let Some(input) = left.remove(&job_id) {
                    *failed = true;
                    rep.failed(job_id, &input, &Failure { code, detail: detail.unwrap_or_default() });
                }
            }
            _ => {}
        };
        for m in early {
            handle(m, &mut left, &mut failed);
        }
        while !left.is_empty() {
            tokio::select! {
                r = c.recv() => match r {
                    Ok(Some(m)) => handle(m, &mut left, &mut failed),
                    Ok(None) => return exit_err(&"helper stopped while jobs were running"),
                    Err(e) => return exit_err(&format!("helper: {e}")),
                },
                _ = tokio::signal::ctrl_c() => {
                    if cancelling {
                        return ExitCode::from(130);
                    }
                    cancelling = true;
                    eprintln!("spindle: cancelling {} job(s)... (Ctrl+C again to leave them running)", left.len());
                    for id in left.keys() {
                        let _ = c.send(&ClientMsg::Cancel { job_id: Some(*id), all: false }).await;
                    }
                }
            }
        }
        if cancelling {
            ExitCode::from(130)
        } else if failed {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        }
    })
}

/// `spindle status`: jobs queued or running in the helper (doesn't start one).
pub fn status(rep: Reporter) -> ExitCode {
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => return exit_err(e),
    };
    rt.block_on(async {
        let not_running = || {
            if rep.json {
                emit(&HelperMsg::Status { jobs: Vec::new() });
            } else {
                println!("No jobs (helper not running).");
            }
            ExitCode::SUCCESS
        };
        let Ok(mut c) = connect(false, ClientKind::Cli).await else {
            return not_running();
        };
        // A helper exiting on idle can accept the connection and then close it unanswered.
        if c.send(&ClientMsg::Status).await.is_err() {
            return not_running();
        }
        match c.recv().await {
            Ok(None) | Err(_) => not_running(),
            Ok(Some(m @ HelperMsg::Status { .. })) if rep.json => {
                emit(&m);
                ExitCode::SUCCESS
            }
            Ok(Some(HelperMsg::Status { jobs })) => {
                if jobs.is_empty() {
                    println!("No jobs.");
                }
                for j in jobs {
                    let input = j.inputs.first().map(|p| p.0.display().to_string()).unwrap_or_default();
                    let state = serde_json::to_value(j.state)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    let pct = j.percent.map(|p| format!(" {p:.0}%")).unwrap_or_default();
                    println!("{}  {state}{pct}  {input}", j.job_id);
                }
                ExitCode::SUCCESS
            }
            other => exit_err(format!("unexpected reply: {other:?}")),
        }
    })
}

/// `spindle cancel <id> | --all`.
pub fn cancel(rep: Reporter, id: Option<JobId>, all: bool) -> ExitCode {
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => return exit_err(e),
    };
    rt.block_on(async {
        let not_running = || {
            println!("No jobs (helper not running).");
            ExitCode::SUCCESS
        };
        let Ok(mut c) = connect(false, ClientKind::Cli).await else {
            return not_running();
        };
        // As in `status`: a helper exiting on idle may close the connection unanswered.
        if c.send(&ClientMsg::Cancel { job_id: id, all }).await.is_err() {
            return not_running();
        }
        match c.recv().await {
            Ok(None) | Err(_) => not_running(),
            Ok(Some(m @ HelperMsg::Cancelled { count })) => {
                if rep.json {
                    emit(&m);
                } else {
                    println!("Cancelled {count} job(s).");
                }
                if count == 0 && id.is_some() { ExitCode::FAILURE } else { ExitCode::SUCCESS }
            }
            other => exit_err(format!("unexpected reply: {other:?}")),
        }
    })
}

pub fn invalid_id(s: &str) -> Failure {
    Failure::new(ErrorCode::PathError, format!("not a job id: {s}"))
}
