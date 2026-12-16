//! Office jobs (`PLAN.md` step 6): one long-lived Office host per app
//! (`spindle --worker --office <app>`), jobs one at a time, stopped after `office_idle_s`
//! without one (Office quits with it), or when the helper exits.
//!
//! The host and the Office it starts share a Job Object: Office is started by COM (not as a
//! child), so the host reports its PID (`office_started`) and the helper adopts it. Timeout,
//! cancel or a crash end the host hard, and the job's closing kills that Office too; an
//! Office that couldn't be adopted is killed by PID. The user's own PowerPoint (`owned:
//! false`) is never adopted or killed.

use super::{Attempt, Helper, input_bytes, lock, rate};
use spindle_core::OfficeApp;
use spindle_core::protocol::{HelperMsg, JobState, OfficeNote, OfficeStarted, WorkerJob, from_line, to_line};
use spindle_core::sandbox;
use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Processes the host's Job Object holds besides the host: Office and the helpers it starts.
const OFFICE_EXTRA_PROCESSES: u32 = 16;
/// After closing the host's stdin: time for it to close Office and exit.
const QUIT_GRACE: Duration = Duration::from_secs(20);
/// After the host exited: time for the Office it quit to finish shutting down before the
/// Job Object closes (which would kill it mid-way).
const OFFICE_EXIT_GRACE: Duration = Duration::from_secs(10);

struct OfficeHost {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: tokio::io::Lines<BufReader<ChildStdout>>,
    /// Holds the host's Job Object; dropping it kills everything still inside.
    confined: spindle_platform::Confined,
    pid: Option<u32>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    /// The Office the host started, if we own it.
    office: Option<u32>,
    /// That Office couldn't join the Job Object: kill it by PID with the host.
    loose: bool,
}

type Slot = Arc<tokio::sync::Mutex<Option<OfficeHost>>>;

/// The hosts, one slot per app, and a use counter per app for idle stops.
#[derive(Default)]
pub(crate) struct Offices {
    slots: Mutex<HashMap<OfficeApp, Slot>>,
    used: Mutex<HashMap<OfficeApp, u64>>,
    spawned: AtomicU64,
}

fn job_of(m: &HelperMsg) -> Option<spindle_core::protocol::JobId> {
    match m {
        HelperMsg::Done { job_id, .. } | HelperMsg::Failed { job_id, .. } => Some(*job_id),
        _ => None,
    }
}

impl Helper {
    fn office_slot(&self, app: OfficeApp) -> Slot {
        lock(&self.inner.offices.slots).entry(app).or_default().clone()
    }

    fn office_use(&self, app: OfficeApp) -> u64 {
        let mut used = lock(&self.inner.offices.used);
        let n = used.entry(app).or_default();
        *n += 1;
        *n
    }

    /// Run one job in `app`'s host, starting the host if needed. Jobs for the same app wait
    /// their turn here (Office does one document at a time).
    pub(crate) async fn run_office(
        &self,
        app: OfficeApp,
        wj: &WorkerJob,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Attempt {
        let slot = self.office_slot(app);
        let mut guard = tokio::select! {
            g = slot.lock() => g,
            _ = cancel.cancelled() => return Attempt::Cancelled,
            _ = tokio::time::sleep_until(deadline) => return Attempt::TimedOut,
        };
        self.office_use(app);
        // A host that exited meanwhile (crashed while idle): replace it.
        if let Some(h) = guard.as_mut()
            && h.child.try_wait().ok().flatten().is_some()
            && let Some(h) = guard.take()
        {
            self.end_host(h, true).await;
        }
        if guard.is_none() {
            match self.spawn_office(app) {
                Ok(h) => *guard = Some(h),
                Err(e) => return Attempt::Crashed(e),
            }
        }
        let host = guard.as_mut().expect("set above");
        let attempt = self.office_job(host, wj, cancel, deadline).await;
        match attempt {
            // The host is fine (a failed document is still a finished job): keep it warm.
            Attempt::Finished(_) => {
                let n = self.office_use(app);
                self.stop_when_idle(app, slot.clone(), n);
            }
            _ => {
                if let Some(h) = guard.take() {
                    self.end_host(h, true).await;
                }
            }
        }
        attempt
    }

    async fn office_job(
        &self,
        host: &mut OfficeHost,
        wj: &WorkerJob,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Attempt {
        let Some(stdin) = host.stdin.as_mut() else {
            return Attempt::Crashed("Office host input closed".into());
        };
        if let Err(e) = stdin.write_all(to_line(wj).as_bytes()).await {
            return Attempt::Crashed(format!("Office host: {e}"));
        }
        let _ = stdin.flush().await;
        let id = wj.job_id;
        let (started, in_bytes) = (Instant::now(), input_bytes(&wj.job));
        let silence = self.inner.cfg.silence;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Attempt::Cancelled,
                _ = tokio::time::sleep_until(deadline) => return Attempt::TimedOut,
                r = tokio::time::timeout(silence, host.lines.next_line()) => match r {
                    Err(_) => return Attempt::Crashed(format!("Office host silent for {} s", silence.as_secs())),
                    Ok(Ok(Some(line))) => {
                        if let Ok(note) = serde_json::from_str::<OfficeNote>(&line) {
                            adopt(host, note.office_started);
                            continue;
                        }
                        match from_line::<HelperMsg>(&line) {
                            Ok(HelperMsg::Progress { job_id, percent, mut speed, mut eta_s, .. }) if job_id == id => {
                                if speed.is_none() && eta_s.is_none() {
                                    (speed, eta_s) = rate(started.elapsed(), percent, in_bytes);
                                }
                                self.set_state(id, JobState::Running, percent);
                                self.emit(HelperMsg::Progress { job_id: id, state: JobState::Running, percent, speed, eta_s });
                            }
                            Ok(m) if job_of(&m) == Some(id) => return Attempt::Finished(m),
                            Ok(_) => {}
                            Err(e) => return Attempt::Crashed(format!("bad Office host output {line:?}: {e}")),
                        }
                    }
                    Ok(Ok(None)) | Ok(Err(_)) => {
                        // The host exited mid-job (Office went away: exit 3), or was stopped.
                        let status = tokio::time::timeout(silence, host.child.wait()).await;
                        if let Ok(Ok(s)) = &status
                            && let Some(hit) = host.confined.limit_hit(s)
                        {
                            return Attempt::Limit(hit);
                        }
                        let tail: Vec<String> = lock(&host.stderr).iter().cloned().collect();
                        return Attempt::Crashed(format!("Office host ended ({status:?}); stderr: {}", tail.join(" | ")));
                    }
                },
            }
        }
    }

    fn spawn_office(&self, app: OfficeApp) -> Result<OfficeHost, String> {
        let cfg = &self.inner.cfg;
        let mut std_cmd = std::process::Command::new(&cfg.worker_exe);
        std_cmd
            .args(["--worker", "--office", app.arg()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .envs(cfg.worker_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        spindle_platform::hide_window(&mut std_cmd);
        // Memory per process (host and Office), kill on close. No CPU-time cap: the host
        // serves many jobs; each job's wall-clock timeout still applies.
        let spec = sandbox::Spec {
            memory_bytes: self.live().worker_memory,
            extra_processes: OFFICE_EXTRA_PROCESSES,
            ..Default::default()
        };
        let n = self.inner.offices.spawned.fetch_add(1, Ordering::Relaxed);
        let mut confined = if cfg.confine {
            spindle_platform::confine(&mut std_cmd, &format!("office-{}-{n}", app.arg()), &spec)
        } else {
            spindle_platform::Confined::default()
        };
        let mut cmd = Command::from(std_cmd);
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| format!("spawn Office host: {e}"))?;
        let pid = child.id();
        if let Some(p) = pid {
            lock(&self.inner.workers).insert(p);
        }
        if let Err(e) = confined.started(pid) {
            eprintln!("spindle helper: Office host limits not applied: {e}");
        }
        let stderr = Arc::new(Mutex::new(VecDeque::<String>::new()));
        if let Some(err) = child.stderr.take() {
            let tail = stderr.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let mut t = lock(&tail);
                    if t.len() == 20 {
                        t.pop_front();
                    }
                    t.push_back(l);
                }
            });
        }
        let stdin = child.stdin.take();
        let lines = BufReader::new(child.stdout.take().ok_or("Office host stdout")?).lines();
        Ok(OfficeHost { child, stdin, lines, confined, pid, stderr, office: None, loose: false })
    }

    /// Stop the host after `office_idle` unless another job of `app` came meanwhile.
    fn stop_when_idle(&self, app: OfficeApp, slot: Slot, n: u64) {
        let idle = self.live().office_idle;
        let helper = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            let mut guard = slot.lock().await;
            if lock(&helper.inner.offices.used).get(&app) != Some(&n) {
                return; // used since; that job scheduled its own stop
            }
            if let Some(h) = guard.take() {
                helper.end_host(h, false).await;
            }
        });
    }

    /// End a host: `kill` at once (timeout, cancel, crash), else close its input so it quits
    /// Office and exits, killed if it takes longer than [`QUIT_GRACE`].
    async fn end_host(&self, mut h: OfficeHost, kill: bool) {
        if let Some(p) = h.pid {
            lock(&self.inner.workers).remove(&p);
        }
        let mut killed = kill;
        if !kill {
            drop(h.stdin.take());
            if tokio::time::timeout(QUIT_GRACE, h.child.wait()).await.is_err() {
                killed = true;
            }
        }
        if killed {
            let _ = h.child.kill().await;
            if h.loose
                && let Some(p) = h.office
            {
                spindle_platform::kill_process(p);
            }
        } else if let Some(p) = h.office {
            // Office was told to quit: let it finish before the Job Object closes on it.
            let _ = tokio::task::spawn_blocking(move || spindle_platform::wait_process(p, OFFICE_EXIT_GRACE))
                .await;
        }
        drop(h); // the Job Object closes: anything left inside is killed
    }
}

/// Note the Office the host started; ours joins the host's Job Object.
fn adopt(host: &mut OfficeHost, s: OfficeStarted) {
    let Some(pid) = s.pid.filter(|_| s.owned) else { return };
    host.office = Some(pid);
    if let Err(e) = host.confined.adopt(pid) {
        eprintln!("spindle helper: Office (pid {pid}) not in the host's job: {e}");
        host.loose = true;
    }
}
