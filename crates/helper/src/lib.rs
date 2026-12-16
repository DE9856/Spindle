//! Per-session helper core: queue, pools, worker supervision, events. The IPC server (step 3)
//! drives this; the helper itself never opens user files (CLAUDE.md hard rule): it reads only
//! names and sizes, and every job runs in a fresh `spindle --worker` process.
//!
//! Per job: wait for a pool slot (FIFO) and a memory slot -> reserve the output name (an empty
//! `.part` file or staging folder, [`output`]) -> reserve disk space (estimate from extension +
//! size) -> spawn a worker that writes only into that `.part` -> forward its progress -> commit
//! the output (rename into place) -> done / failed.
//! A worker that crashes or goes silent for `silence` is retried once on an emptied `.part`;
//! `timeout` is final. Cancel: ask the worker to stop, kill it after `stop_grace`, delete the
//! `.part` (a cancelled extraction keeps its finished files).

pub mod client;
pub mod folder;
pub mod gpu;
pub mod history;
mod office;
pub mod output;
pub mod server;
mod shared;

use spindle_core::notice::{self, Notice};
use spindle_core::protocol::{
    ClientKind, HelperMsg, JobId, JobSpec, JobState, JobStatus, Op, WirePath, WorkerJob, from_line, to_line,
};
use spindle_core::sandbox;
use spindle_core::space::{self, Reservations};
use spindle_core::{Category, ErrorCode, Format};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Notify as Wake, OwnedSemaphorePermit, Semaphore, broadcast};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Which pool a job runs in (sizes from `CLAUDE.md` Runtime model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Pool {
    /// Images, audio: one per core.
    PerCore,
    /// Video stream copy: disk-bound. Also where a video job goes when its probe failed.
    Remux,
    /// Video encode on CPU (OpenH264/SVT-AV1, GIF, animated images -> video).
    VideoCpu,
    /// Video encode on a GPU encoder (sessions are limited per GPU).
    VideoGpu,
    /// Extract / compress.
    Archive,
    /// Documents (Office instance count, phase 6).
    Docs,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// The `spindle` binary; workers are `<exe> --worker`.
    pub worker_exe: PathBuf,
    /// Extra environment for workers (tests).
    pub worker_env: Vec<(String, String)>,
    pub pool_sizes: BTreeMap<Pool, usize>,
    /// Jobs running at once across all pools (memory cap).
    pub max_parallel: usize,
    /// A worker silent this long is treated as crashed (`CLAUDE.md`: 60 s).
    pub silence: Duration,
    /// Grace period between "stop" and kill on cancel/timeout (3 s).
    pub stop_grace: Duration,
    /// Time limits: video `video_base + video_per_gb * GB`; archives `other + archive_per_gb`;
    /// everything else `other`.
    pub other_timeout: Duration,
    pub video_base: Duration,
    pub video_per_gb: Duration,
    pub archive_per_gb: Duration,
    /// Tests: pretend this much space is free everywhere.
    pub fake_free_space: Option<u64>,
    /// History database (`<state dir>/history.db`); `None` keeps no history.
    pub history: Option<PathBuf>,
    /// Where batch notifications go (only for jobs from the menu and the app).
    pub notify: Notify,
    /// Which matrix pairs `targets` offers (the binary passes `engines::built`; the helper
    /// doesn't link the engines).
    pub offer: fn(spindle_core::Detected, Format) -> bool,
    /// Settings: "Convert contents" includes subfolders unless the job says otherwise.
    pub recursive_folders: bool,
    /// Settings: extraction limits, sent to every extract job.
    pub caps: spindle_core::safety::Caps,
    /// Settings: quality preset for jobs that don't name one (`options.quality`).
    pub quality: spindle_core::settings::Quality,
    /// Settings (`output`): put outputs here instead of next to the source.
    pub output_base: Option<PathBuf>,
    /// `Downloads/Spindle`: outputs go here when the source folder can't be written.
    pub fallback_dir: Option<PathBuf>,
    /// Menu requests for the same action this close together share one batch (Explorer
    /// starts one `spindle enqueue` per selected file).
    pub menu_join: Duration,
    /// Menu "Compress to" requests are held this long after the last one for the same
    /// target and folder, then packed into one archive.
    pub menu_gather: Duration,
    /// Use GPU encoders for video encodes: the first video job runs the probe (or reads its
    /// cache, [`gpu::report`]). Off in [`Config::new`]; the binary turns it on.
    pub gpu: bool,
    /// The probe cache (`<state>/gpu.json`).
    pub gpu_cache: Option<PathBuf>,
    /// Per-job scratch folders go here (`<state>/scratch`); `None`: no scratch folder.
    pub scratch_dir: Option<PathBuf>,
    /// Memory limit per worker, and per video worker (bytes, already capped at RAM/2).
    pub worker_memory: u64,
    pub video_worker_memory: u64,
    /// Put OS limits on workers (Linux cgroups + RLIMIT_CPU): set up once in
    /// [`Helper::new`]. Off in [`Config::new`] (tests opt in); the binary turns it on.
    pub confine: bool,
    /// The Office program this build and machine use for an input format, if any (the binary
    /// passes detection, `platform::office`, limited to what it drives). Such jobs run in a
    /// warm Office host (`office.rs`). Default: none (tests opt in).
    pub office_engine: fn(Format) -> Option<spindle_core::OfficeApp>,
    /// Settings (`office_idle_s`): an Office host stops this long after its last job.
    pub office_idle: Duration,
}

/// Notification output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notify {
    Off,
    /// The desktop's notification service.
    Desktop,
    /// Tests: append each notice as one JSON line to this file.
    Log(PathBuf),
}

impl Notify {
    /// Show `n`. `exiting`: the caller is about to exit, so send it now and don't wait for
    /// clicks (otherwise a thread waits for "Open folder").
    pub fn send(&self, n: Notice, exiting: bool) {
        match self {
            Notify::Off => {}
            Notify::Desktop if exiting => spindle_platform::notify_now(&n),
            Notify::Desktop => spindle_platform::notify(n),
            Notify::Log(path) => {
                use std::io::Write;
                let line = serde_json::to_string(&n).unwrap_or_default() + "\n";
                let file = std::fs::OpenOptions::new().create(true).append(true).open(path);
                if let Err(e) = file.and_then(|mut f| f.write_all(line.as_bytes())) {
                    eprintln!("spindle: notification log {}: {e}", path.display());
                }
            }
        }
    }
}

/// Memory to plan per parallel job (same rule as the CLI; see `.project-memory/perf.md`).
const MEMORY_PER_JOB: u64 = 512 * 1024 * 1024;

/// Jobs at once when `max_parallel_jobs` is 0: one per core, limited by free memory.
fn auto_parallel() -> usize {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let by_memory =
        spindle_platform::available_memory().map_or(cores, |m| (m / MEMORY_PER_JOB).max(1) as usize);
    cores.min(by_memory)
}

impl Config {
    pub fn new(worker_exe: PathBuf) -> Self {
        let defaults = spindle_core::settings::Settings::default();
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let by_memory =
            spindle_platform::available_memory().map_or(cores, |m| (m / MEMORY_PER_JOB).max(1) as usize);
        let pool_sizes = BTreeMap::from([
            (Pool::PerCore, cores),
            (Pool::Remux, 2),
            (Pool::VideoCpu, 1),
            (Pool::VideoGpu, 2),
            (Pool::Archive, 2),
            // One per Office app (Word, Excel, PowerPoint); each app's host takes one at a time.
            (Pool::Docs, 3),
        ]);
        Config {
            worker_exe,
            worker_env: Vec::new(),
            pool_sizes,
            max_parallel: cores.min(by_memory),
            silence: Duration::from_secs(60),
            stop_grace: Duration::from_secs(3),
            other_timeout: Duration::from_secs(120),
            video_base: Duration::from_secs(600),
            video_per_gb: Duration::from_secs(120),
            archive_per_gb: Duration::from_secs(60),
            fake_free_space: None,
            history: None,
            notify: Notify::Off,
            offer: |_, _| true,
            recursive_folders: false,
            caps: spindle_core::safety::Caps::default(),
            quality: spindle_core::settings::Quality::default(),
            output_base: None,
            fallback_dir: None,
            menu_join: Duration::from_secs(1),
            menu_gather: Duration::from_millis(400),
            gpu: false,
            gpu_cache: None,
            scratch_dir: None,
            confine: false,
            office_engine: |_| None,
            office_idle: Duration::from_secs(defaults.office_idle_s),
            worker_memory: sandbox::memory_cap(defaults.worker_memory_mb, spindle_platform::total_memory()),
            video_worker_memory: sandbox::memory_cap(
                defaults.video_worker_memory_mb,
                spindle_platform::total_memory(),
            ),
        }
    }
}

/// Format guessed from a file name, for scheduling, estimates and the app's target lists only
/// (never opened here; the worker detects by content).
pub fn ext_format(p: &Path) -> Option<Format> {
    let name = p.file_name()?.to_str()?.to_ascii_lowercase();
    for double in ["tar.gz", "tar.bz2", "tar.xz", "tar.zst"] {
        if name.ends_with(double) {
            return Format::from_name(double);
        }
    }
    Format::from_name(Path::new(&name).extension()?.to_str()?)
}

fn pool_for(spec: &JobSpec) -> Pool {
    match spec.op {
        Op::Extract | Op::Compress => Pool::Archive,
        Op::Tool => Pool::PerCore,
        Op::Convert => {
            let to = spec.target.as_deref().and_then(Format::from_name);
            let from = spec.inputs.first().and_then(|p| ext_format(&p.0));
            let cat = |f: Option<Format>| f.map(Format::category);
            match (cat(from), to) {
                (_, Some(Format::Gif)) if cat(from) == Some(Category::Video) => Pool::VideoCpu,
                (Some(Category::Video), Some(t)) if t.category() == Category::Video => Pool::Remux,
                (Some(Category::Image), Some(t)) if t.category() == Category::Video => Pool::VideoCpu,
                // Built-in document pairs are light, single-file work; Docs is for Office.
                (Some(Category::Document), Some(t))
                    if from.is_some_and(|f| spindle_core::matrix::builtin_document(f, t)) =>
                {
                    Pool::PerCore
                }
                (Some(Category::Document), _) => Pool::Docs,
                _ => Pool::PerCore,
            }
        }
    }
}

/// Speed (input bytes/s) and seconds left from `percent` after `elapsed`, for workers that
/// report only a percentage (all of them today): straight-line, so it settles as the job
/// runs. Nothing until 2 s and 1% in (early numbers swing wildly).
fn rate(elapsed: Duration, percent: Option<f32>, in_bytes: u64) -> (Option<f64>, Option<u64>) {
    let (secs, Some(p)) = (elapsed.as_secs_f64(), percent) else { return (None, None) };
    let p = f64::from(p);
    if secs < 2.0 || !(1.0..100.0).contains(&p) {
        return (None, None);
    }
    let speed = (in_bytes > 0).then(|| in_bytes as f64 * p / 100.0 / secs);
    let eta = (secs * (100.0 - p) / p).round() as u64;
    (speed, Some(eta))
}

fn input_bytes(spec: &JobSpec) -> u64 {
    spec.inputs.iter().map(|p| std::fs::metadata(&p.0).map(|m| m.len()).unwrap_or(0)).sum()
}

/// Where outputs go (for the free-space check).
fn output_dir(spec: &JobSpec) -> PathBuf {
    if let Some(into) =
        spec.options.get("into").and_then(|v| serde_json::from_value::<WirePath>(v.clone()).ok())
    {
        return into.0;
    }
    spec.inputs
        .first()
        .and_then(|p| p.0.parent())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn estimate(spec: &JobSpec, bytes: u64) -> u64 {
    let job = match spec.op {
        Op::Convert => {
            let from = spec.inputs.first().and_then(|p| ext_format(&p.0)).unwrap_or(Format::Png);
            let to = spec.target.as_deref().and_then(Format::from_name).unwrap_or(Format::Png);
            space::Job::Convert { from, to, in_bytes: bytes }
        }
        Op::Extract => space::Job::Extract { in_bytes: bytes, declared: None },
        Op::Compress | Op::Tool => space::Job::Compress { total: bytes },
    };
    space::estimate(job)
}

/// One job per input for convert/extract (each file is its own job); compress stays whole.
fn split(spec: JobSpec) -> Vec<JobSpec> {
    match spec.op {
        Op::Convert | Op::Extract if spec.inputs.len() > 1 => {
            spec.inputs.iter().map(|i| JobSpec { inputs: vec![i.clone()], ..spec.clone() }).collect()
        }
        _ => vec![spec],
    }
}

struct Entry {
    state: JobState,
    inputs: Vec<WirePath>,
    percent: Option<f32>,
    cancel: CancellationToken,
    /// Set when the batch (one `enqueue`) wants notifications.
    batch: Option<Arc<Mutex<Batch>>>,
}

/// One `enqueue` from the menu or the app: one notification when its last job ends, one per
/// failed file (at most `MAX_FAILURE_NOTICES`, then one summing up the rest).
struct Batch {
    /// Notify (menu/app client); otherwise the batch only tracks folder-job output folders.
    notify: bool,
    /// From the app: silent while its window has focus (it shows the result itself).
    app: bool,
    /// Output folders created for folder jobs: empty ones are removed when the batch ends.
    roots: Vec<PathBuf>,
    /// `Downloads/Spindle`: outputs there are explained in the notification.
    fallback: Option<PathBuf>,
    op: Op,
    target: Option<String>,
    total: usize,
    left: usize,
    outputs: Vec<PathBuf>,
    failed: usize,
}

/// A job waiting in a pool's queue.
struct Queued {
    id: JobId,
    spec: JobSpec,
    pool: Pool,
    bytes: u64,
    cancel: CancellationToken,
    /// Expected output size from the worker's probe (replaces the input-size guess).
    need: Option<u64>,
    /// Queue order: (request, video length in ms, input bytes, arrival). Requests run in
    /// order; within one, shortest video first (CLAUDE.md), else as listed.
    key: (u64, u64, u64, u64),
}

/// One pool's waiting jobs, taken smallest key first.
#[derive(Default)]
struct PoolQueue {
    items: Mutex<BTreeMap<(u64, u64, u64, u64), Queued>>,
    wake: Wake,
}

/// Probes running at once (each is a short worker run that only opens the file).
const PROBES: usize = 4;
/// A probe taking longer than this is abandoned; the job runs unprobed (in `Remux`).
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Video -> video conversions (not GIF) are probed first: remux or encode decides the pool.
fn needs_probe(spec: &JobSpec, pool: Pool) -> bool {
    spec.op == Op::Convert && pool == Pool::Remux
}

struct Inner {
    cfg: Config,
    pools: BTreeMap<Pool, Arc<Semaphore>>,
    global: Arc<Semaphore>,
    events: broadcast::Sender<HelperMsg>,
    jobs: Mutex<BTreeMap<JobId, Entry>>,
    ledger: Mutex<Reservations>,
    /// One ordered queue per pool, drained by that pool's dispatcher task.
    queues: BTreeMap<Pool, Arc<PoolQueue>>,
    /// Dispatchers run (started by the first job, inside the runtime).
    started: std::sync::atomic::AtomicBool,
    /// Request and arrival counters for queue keys.
    requests: std::sync::atomic::AtomicU64,
    arrivals: std::sync::atomic::AtomicU64,
    probes: Arc<Semaphore>,
    history: Option<history::History>,
    /// The last menu batch, which the next menu request for the same action may join.
    last_menu: Mutex<Option<MenuBatch>>,
    /// Menu compress jobs still collecting inputs, by (target, folder).
    gathering: Mutex<BTreeMap<(String, PathBuf), Gathering>>,
    /// GPU encoders, probed when the first video job needs them.
    gpu: tokio::sync::OnceCell<Mutex<spindle_core::gpu::GpuReport>>,
    /// PIDs of running workers: the IPC server refuses connections from them.
    workers: Mutex<std::collections::HashSet<u32>>,
    /// Settings that apply without a restart (`reload_settings`).
    live: Mutex<Live>,
    /// The automatic parallel-job count (`max_parallel_jobs: 0`).
    auto_parallel: usize,
    /// The app window has focus: its jobs' notifications are skipped.
    app_focused: std::sync::atomic::AtomicBool,
    /// Warm Office hosts, one per app.
    offices: office::Offices,
}

/// The settings the helper applies on `reload_settings`, without a restart.
#[derive(Debug, Clone, PartialEq)]
pub struct Live {
    pub max_parallel: usize,
    pub recursive_folders: bool,
    pub caps: spindle_core::safety::Caps,
    pub quality: spindle_core::settings::Quality,
    pub worker_memory: u64,
    pub video_worker_memory: u64,
    pub output_base: Option<PathBuf>,
    /// Idle exit; `None` = the server's own (start-up) value.
    pub idle: Option<Duration>,
    /// An Office host stops this long after its last job.
    pub office_idle: Duration,
}

/// Idle exit from the settings (default 5 min); debug builds: `SPINDLE_IDLE_MS` (tests).
pub fn idle_for(settings: &spindle_core::settings::Settings) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("SPINDLE_IDLE_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(settings.idle_timeout_s)
}

/// Where the `output` setting puts outputs (`None` = next to the source). `downloads` is
/// Downloads/Spindle.
pub fn output_base(settings: &spindle_core::settings::Settings, downloads: Option<&Path>) -> Option<PathBuf> {
    use spindle_core::settings::OutputRule;
    match settings.output {
        OutputRule::NextToSource => None,
        OutputRule::Downloads => downloads.map(Path::to_path_buf),
        OutputRule::Folder => settings.output_folder.clone(),
    }
}

/// Registers a running worker's PID (before it gets its job); removed on drop.
struct WorkerPid {
    helper: Helper,
    pid: Option<u32>,
}

impl WorkerPid {
    fn new(helper: &Helper, pid: Option<u32>) -> WorkerPid {
        if let Some(p) = pid {
            lock(&helper.inner.workers).insert(p);
        }
        WorkerPid { helper: helper.clone(), pid }
    }
}

impl Drop for WorkerPid {
    fn drop(&mut self) {
        if let Some(p) = self.pid {
            lock(&self.helper.inner.workers).remove(&p);
        }
    }
}

struct MenuBatch {
    at: Instant,
    op: Op,
    target: Option<String>,
    batch: std::sync::Weak<Mutex<Batch>>,
}

struct Gathering {
    id: JobId,
    spec: JobSpec,
    /// Bumped on every addition; the timer dispatches once it stays the same.
    generation: u64,
}

/// The helper core. Cheap to clone; all clones share state.
#[derive(Clone)]
pub struct Helper {
    inner: Arc<Inner>,
}

/// How one worker run ended.
enum Attempt {
    Finished(HelperMsg),
    Cancelled,
    TimedOut,
    Crashed(String),
    /// The OS stopped the worker at a sandbox limit: final, a retry would hit it again.
    Limit(spindle_platform::LimitHit),
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Helper {
    pub fn new(cfg: Config) -> Self {
        if cfg.confine
            && let Err(e) = spindle_platform::sandbox_setup()
        {
            eprintln!("spindle helper: worker limits unavailable ({e}); workers run without them");
        }
        let pools = cfg.pool_sizes.iter().map(|(p, n)| (*p, Arc::new(Semaphore::new((*n).max(1))))).collect();
        let global = Arc::new(Semaphore::new(cfg.max_parallel.max(1)));
        let live = Live {
            max_parallel: cfg.max_parallel.max(1),
            recursive_folders: cfg.recursive_folders,
            caps: cfg.caps,
            quality: cfg.quality,
            worker_memory: cfg.worker_memory,
            video_worker_memory: cfg.video_worker_memory,
            output_base: cfg.output_base.clone(),
            idle: None,
            office_idle: cfg.office_idle,
        };
        let auto_parallel = auto_parallel();
        let (events, _) = broadcast::channel(4096);
        let queues = cfg.pool_sizes.keys().map(|p| (*p, Arc::new(PoolQueue::default()))).collect();
        let history = cfg.history.as_deref().and_then(|p| match history::History::open(p) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("spindle helper: history disabled ({}): {e}", p.display());
                None
            }
        });
        if let Some(h) = &history {
            // A previous helper crashed mid-job: its jobs are failed now, their leftovers go.
            output::remove_paths(&h.recover());
            h.prune(history::KEEP);
        }
        Helper {
            inner: Arc::new(Inner {
                cfg,
                pools,
                global,
                events,
                jobs: Mutex::new(BTreeMap::new()),
                ledger: Mutex::new(Reservations::new()),
                queues,
                started: std::sync::atomic::AtomicBool::new(false),
                requests: std::sync::atomic::AtomicU64::new(0),
                arrivals: std::sync::atomic::AtomicU64::new(0),
                probes: Arc::new(Semaphore::new(PROBES)),
                history,
                last_menu: Mutex::new(None),
                gathering: Mutex::new(BTreeMap::new()),
                gpu: tokio::sync::OnceCell::new(),
                workers: Mutex::new(std::collections::HashSet::new()),
                live: Mutex::new(live),
                auto_parallel,
                app_focused: std::sync::atomic::AtomicBool::new(false),
                offices: office::Offices::default(),
            }),
        }
    }

    /// The settings in force now.
    pub fn live(&self) -> Live {
        lock(&self.inner.live).clone()
    }

    /// Apply `s` (the app saved settings and sent `reload_settings`). Jobs already queued
    /// keep what they were given; new ones get the new values. A smaller parallel-job count
    /// takes effect as running jobs finish. Must be called inside a tokio runtime.
    pub fn apply_settings(&self, s: &spindle_core::settings::Settings) {
        let ram = spindle_platform::total_memory();
        let max_parallel =
            if s.max_parallel_jobs > 0 { s.max_parallel_jobs } else { self.inner.auto_parallel };
        let next = Live {
            max_parallel: max_parallel.max(1),
            recursive_folders: s.recursive_folders,
            caps: s.extraction,
            quality: s.quality,
            worker_memory: sandbox::memory_cap(s.worker_memory_mb, ram),
            video_worker_memory: sandbox::memory_cap(s.video_worker_memory_mb, ram),
            output_base: output_base(s, self.inner.cfg.fallback_dir.as_deref()),
            idle: Some(idle_for(s)),
            office_idle: Duration::from_secs(s.office_idle_s),
        };
        let before = std::mem::replace(&mut *lock(&self.inner.live), next.clone()).max_parallel;
        let global = &self.inner.global;
        if next.max_parallel > before {
            global.add_permits(next.max_parallel - before);
        } else if next.max_parallel < before {
            // Take the extra slots out of circulation as they come free.
            let (sem, n) = (global.clone(), (before - next.max_parallel) as u32);
            tokio::spawn(async move {
                if let Ok(p) = sem.acquire_many_owned(n).await {
                    p.forget();
                }
            });
        }
    }

    /// Idle exit set by `reload_settings`, if any.
    pub fn idle(&self) -> Option<Duration> {
        lock(&self.inner.live).idle
    }

    /// The app's window gained or lost focus (`app_focus`; cleared when it disconnects).
    pub fn set_app_focused(&self, focused: bool) {
        self.inner.app_focused.store(focused, std::sync::atomic::Ordering::Relaxed);
    }

    /// The process `pid` is one of our workers or was started by one: its IPC connection is
    /// refused, so a compromised worker can't queue or cancel jobs (Landlock blocks the
    /// socket only from ABI 9).
    pub fn is_worker(&self, pid: u32) -> bool {
        let workers = lock(&self.inner.workers).clone();
        spindle_platform::is_worker_process(pid, &workers)
    }

    /// Start one dispatcher per pool (once). Each waits for a pool slot, takes the job with the
    /// smallest key (request order; shortest video first), waits for a memory slot, then
    /// starts it: queue order regardless of task scheduling.
    fn start_dispatchers(&self) {
        if self.inner.started.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        for (pool, queue) in &self.inner.queues {
            let (me, pool, queue) = (self.clone(), *pool, queue.clone());
            tokio::spawn(async move {
                let sem = me.inner.pools[&pool].clone();
                loop {
                    // A free slot first, then the best job waiting at that moment: jobs
                    // that arrive while the pool is busy still get sorted in.
                    let Ok(slot) = sem.clone().acquire_owned().await else { return };
                    let q = loop {
                        let next = lock(&queue.items).pop_first();
                        match next {
                            Some((_, q))
                                if q.cancel.is_cancelled() || !lock(&me.inner.jobs).contains_key(&q.id) =>
                            {
                                continue; // cancelled while queued: already reported by `cancel`
                            }
                            Some((_, q)) => break q,
                            None => queue.wake.notified().await,
                        }
                    };
                    let global = me.inner.global.clone();
                    let permits = tokio::select! {
                        biased;
                        _ = q.cancel.cancelled() => None,
                        p = global.acquire_owned() => p.ok().map(|b| (slot, b)),
                    };
                    let job = me.clone();
                    match permits {
                        Some(permits) => {
                            tokio::spawn(async move { job.run_job(q, permits).await });
                        }
                        None => job.finish(HelperMsg::failed(
                            q.id,
                            ErrorCode::Cancelled,
                            Some("cancelled while queued".into()),
                        )),
                    }
                }
            });
        }
    }

    /// All events from now on: `accepted`, `progress` (state changes and worker progress),
    /// `done`, `failed` (cancelled jobs fail with `cancelled`).
    pub fn subscribe(&self) -> broadcast::Receiver<HelperMsg> {
        self.inner.events.subscribe()
    }

    fn emit(&self, msg: HelperMsg) {
        let _ = self.inner.events.send(msg);
    }

    /// Queue jobs without notifications (as for the CLI); see `enqueue_for`.
    pub fn enqueue(&self, specs: Vec<JobSpec>) -> Vec<JobId> {
        self.enqueue_for(specs, ClientKind::Cli)
    }

    /// `submit`, ignoring a refused folder job (tests).
    pub fn enqueue_for(&self, specs: Vec<JobSpec>, client: ClientKind) -> Vec<JobId> {
        self.submit(specs, client).map(|s| s.ids).unwrap_or_default()
    }

    /// Queue jobs for a client; returns their ids (one per input for convert/extract, one per
    /// file of a folder job) and inputs. Jobs from the menu or the app notify (`CLAUDE.md`);
    /// the CLI prints instead. A folder job that can't run (no files, too many) refuses the
    /// whole request with a one-line reason. Must be called from inside a tokio runtime.
    pub fn submit(&self, specs: Vec<JobSpec>, client: ClientKind) -> Result<Submitted, Refused> {
        let first = specs.first().map(|s| (s.op, s.target.clone()));
        let notify = client != ClientKind::Cli && self.inner.cfg.notify != Notify::Off;
        if client == ClientKind::Menu && !specs.is_empty() && specs.iter().all(|s| s.op == Op::Compress) {
            return Ok(self.gather_compress(specs, notify));
        }
        let (specs, roots) = self.expand_folders(specs, client)?;
        let batch: Vec<(JobId, JobSpec, Pool, u64)> = specs
            .into_iter()
            .flat_map(split)
            .map(|s| {
                let pool = pool_for(&s);
                let bytes = input_bytes(&s);
                (JobId::new(), s, pool, bytes)
            })
            .collect();
        // Ids in request order (clients map them to their inputs) ...
        let ids: Vec<JobId> = batch.iter().map(|(id, ..)| *id).collect();
        let inputs: Vec<WirePath> = batch.iter().filter_map(|(_, s, ..)| s.inputs.first().cloned()).collect();
        if let Some(h) = &self.inner.history {
            for (id, spec, ..) in &batch {
                h.queued(*id, spec);
            }
        }
        let menu = client == ClientKind::Menu;
        let joined = first
            .as_ref()
            .filter(|_| menu && !batch.is_empty())
            .and_then(|(op, target)| self.join_menu_batch(*op, target, batch.len(), &roots));
        let group = joined.or_else(|| {
            first.filter(|_| (notify || !roots.is_empty()) && !batch.is_empty()).map(|(op, target)| {
                let app = client == ClientKind::App;
                let b = self.new_batch(notify, app, roots.clone(), op, target.clone(), batch.len());
                if menu {
                    *lock(&self.inner.last_menu) =
                        Some(MenuBatch { at: Instant::now(), op, target, batch: Arc::downgrade(&b) });
                }
                b
            })
        });
        {
            let mut jobs = lock(&self.inner.jobs);
            for (id, spec, ..) in &batch {
                jobs.insert(
                    *id,
                    Entry {
                        state: JobState::Queued,
                        inputs: spec.inputs.clone(),
                        percent: None,
                        cancel: CancellationToken::new(),
                        batch: group.clone(),
                    },
                );
            }
        }
        self.emit(HelperMsg::Accepted { job_ids: ids.clone(), tag: None, inputs: inputs.clone() });
        self.start_dispatchers();
        let request = self.inner.requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for (id, spec, pool, bytes) in batch {
            let cancel = lock(&self.inner.jobs)[&id].cancel.clone();
            let video = matches!(pool, Pool::Remux | Pool::VideoCpu | Pool::VideoGpu);
            // Videos: shortest first, by input size until the probe knows the length.
            let key = (request, 0, if video { bytes } else { 0 }, 0);
            let q = Queued { id, spec, pool, bytes, cancel, need: None, key };
            if needs_probe(&q.spec, pool) {
                let me = self.clone();
                tokio::spawn(async move { me.probe_then_queue(q).await });
            } else {
                self.push(q);
            }
        }
        if group.is_none() {
            for r in &roots {
                folder::prune_empty(r); // nothing was queued for it
            }
        }
        Ok(Submitted { ids, inputs })
    }

    fn new_batch(
        &self,
        notify: bool,
        app: bool,
        roots: Vec<PathBuf>,
        op: Op,
        target: Option<String>,
        total: usize,
    ) -> Arc<Mutex<Batch>> {
        // With an output rule, outputs in Downloads/Spindle are the user's choice: no note.
        let rule = lock(&self.inner.live).output_base.is_some();
        Arc::new(Mutex::new(Batch {
            notify,
            app,
            roots,
            fallback: if rule { None } else { self.inner.cfg.fallback_dir.clone() },
            op,
            target,
            total,
            left: total,
            outputs: Vec::new(),
            failed: 0,
        }))
    }

    /// Join the last menu batch if it is for the same action, recent and still running.
    fn join_menu_batch(
        &self,
        op: Op,
        target: &Option<String>,
        n: usize,
        roots: &[PathBuf],
    ) -> Option<Arc<Mutex<Batch>>> {
        let mut last = lock(&self.inner.last_menu);
        let m = last.as_mut()?;
        if m.at.elapsed() > self.inner.cfg.menu_join || m.op != op || &m.target != target {
            return None;
        }
        let batch = m.batch.upgrade()?;
        {
            let mut b = lock(&batch);
            if b.left == 0 {
                return None;
            }
            b.total += n;
            b.left += n;
            b.roots.extend_from_slice(roots);
        }
        m.at = Instant::now();
        Some(batch)
    }

    /// Menu compress requests: requests for the same target and folder that arrive within
    /// `menu_gather` of each other become one archive (one job id for all of them).
    fn gather_compress(&self, specs: Vec<JobSpec>, notify: bool) -> Submitted {
        let mut ids = Vec::new();
        let mut inputs = Vec::new();
        for spec in specs {
            let parent =
                spec.inputs.first().and_then(|p| p.0.parent()).map(Path::to_path_buf).unwrap_or_default();
            let key = (spec.target.clone().unwrap_or_default(), parent);
            inputs.extend(spec.inputs.first().cloned());
            let mut gathering = lock(&self.inner.gathering);
            if let Some(g) = gathering.get_mut(&key) {
                let mut jobs = lock(&self.inner.jobs);
                if let Some(entry) = jobs.get_mut(&g.id) {
                    for i in spec.inputs {
                        if !g.spec.inputs.contains(&i) {
                            g.spec.inputs.push(i);
                        }
                    }
                    g.generation += 1;
                    entry.inputs = g.spec.inputs.clone();
                    ids.push(g.id);
                    continue;
                }
            }
            let id = JobId::new();
            let group =
                notify.then(|| self.new_batch(true, false, Vec::new(), Op::Compress, spec.target.clone(), 1));
            lock(&self.inner.jobs).insert(
                id,
                Entry {
                    state: JobState::Queued,
                    inputs: spec.inputs.clone(),
                    percent: None,
                    cancel: CancellationToken::new(),
                    batch: group,
                },
            );
            gathering.insert(key.clone(), Gathering { id, spec, generation: 0 });
            drop(gathering);
            self.emit(HelperMsg::Accepted { job_ids: vec![id], tag: None, inputs: Vec::new() });
            ids.push(id);
            let me = self.clone();
            let quiet = self.inner.cfg.menu_gather;
            tokio::spawn(async move {
                let mut seen = 0;
                loop {
                    tokio::time::sleep(quiet).await;
                    let mut gathering = lock(&me.inner.gathering);
                    match gathering.get(&key) {
                        Some(g) if g.id == id && g.generation == seen => {
                            let g = gathering.remove(&key).expect("present");
                            drop(gathering);
                            me.dispatch(id, g.spec);
                            return;
                        }
                        Some(g) if g.id == id => seen = g.generation,
                        _ => return,
                    }
                }
            });
        }
        Submitted { ids, inputs }
    }

    /// Queue one job whose entry already exists (gathered compress). Skipped if it was
    /// cancelled meanwhile.
    fn dispatch(&self, id: JobId, spec: JobSpec) {
        let Some(cancel) = lock(&self.inner.jobs).get(&id).map(|e| e.cancel.clone()) else { return };
        if let Some(h) = &self.inner.history {
            h.queued(id, &spec);
        }
        let pool = pool_for(&spec);
        let bytes = input_bytes(&spec);
        let request = self.inner.requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.start_dispatchers();
        self.push(Queued { id, spec, pool, bytes, cancel, need: None, key: (request, 0, 0, 0) });
    }

    /// Put `q` in its pool's queue (`key.3` = arrival order is filled in here).
    fn push(&self, mut q: Queued) {
        q.key.3 = self.inner.arrivals.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let queue = &self.inner.queues[&q.pool];
        lock(&queue.items).insert(q.key, q);
        queue.wake.notify_one();
    }

    /// Probe a video job (short worker run), then queue it where it belongs: GPU or CPU
    /// encode, or remux, ordered by its length. A probe that crashes or hangs leaves it in
    /// `Remux` with the GPU decided at run time (as before probing existed).
    async fn probe_then_queue(&self, mut q: Queued) {
        let permit = tokio::select! {
            biased;
            _ = q.cancel.cancelled() => return, // still queued: `cancel` reported it
            p = self.inner.probes.clone().acquire_owned() => p.ok(),
        };
        if !lock(&self.inner.jobs).contains_key(&q.id) {
            return;
        }
        self.set_state(q.id, JobState::Probing, None);
        self.emit(HelperMsg::Progress {
            job_id: q.id,
            state: JobState::Probing,
            percent: None,
            speed: None,
            eta_s: None,
        });
        let probed = tokio::select! {
            biased;
            _ = q.cancel.cancelled() => {
                self.finish(HelperMsg::failed(q.id, ErrorCode::Cancelled, Some("cancelled".into())));
                return;
            }
            r = self.probe(&q) => r,
        };
        drop(permit);
        match probed {
            Some(HelperMsg::Needs { encode, duration_s, out_bytes, .. }) => {
                q.need = Some(out_bytes);
                q.key.1 = duration_s.map_or(u64::MAX, |s| (s * 1000.0) as u64);
                q.pool = if !encode {
                    Pool::Remux
                } else if let Some(g) = self.gpu_encoder_for(q.spec.target.as_deref()).await {
                    q.spec.options.insert("gpu_encoder".into(), g.into());
                    Pool::VideoGpu
                } else {
                    q.spec.options.insert("gpu_encoder".into(), "none".into());
                    Pool::VideoCpu
                };
            }
            Some(m @ HelperMsg::Failed { .. }) => return self.finish(m),
            _ => {} // no answer: run it unprobed
        }
        // Waiting for a slot again. A cancel from here on is handled like a queued job's.
        self.set_state(q.id, JobState::Queued, None);
        if q.cancel.is_cancelled() {
            return self.finish(HelperMsg::failed(q.id, ErrorCode::Cancelled, Some("cancelled".into())));
        }
        self.push(q);
    }

    /// One `probe_only` worker run: its `needs` or `failed` line, `None` if it gave neither.
    async fn probe(&self, q: &Queued) -> Option<HelperMsg> {
        let cfg = &self.inner.cfg;
        let mut spec = q.spec.clone();
        spec.options.insert("probe_only".into(), true.into());
        // The probe only reads its input.
        let sb = sandbox::Spec {
            reads: spec.inputs.clone(),
            memory_bytes: self.live().video_worker_memory,
            cpu_secs: sandbox::cpu_cap(PROBE_TIMEOUT.as_secs(), 1),
            ..Default::default()
        };
        spec.options.insert("sandbox".into(), serde_json::to_value(&sb).unwrap_or_default());
        let mut std_cmd = std::process::Command::new(&cfg.worker_exe);
        std_cmd
            .arg("--worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .envs(cfg.worker_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        spindle_platform::hide_window(&mut std_cmd);
        let mut cmd = Command::from(std_cmd);
        cmd.kill_on_drop(true);
        let mut child = cmd.spawn().ok()?;
        let _registered = WorkerPid::new(self, child.id());
        let line = to_line(&WorkerJob { job_id: q.id, job: spec });
        child.stdin.take()?.write_all(line.as_bytes()).await.ok()?;
        let mut lines = BufReader::new(child.stdout.take()?).lines();
        let answer = tokio::time::timeout(PROBE_TIMEOUT, async {
            while let Ok(Some(l)) = lines.next_line().await {
                match from_line::<HelperMsg>(&l) {
                    Ok(m @ (HelperMsg::Needs { .. } | HelperMsg::Failed { .. })) => return Some(m),
                    _ => continue,
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        let _ = child.kill().await;
        answer
    }

    /// Replace folder jobs (`convert` with `options.contents`) by one job per file. Over
    /// `MAX_FOLDER_FILES` is refused, except an app job with `options.many_files` (the user
    /// confirmed), which goes up to `MAX_FOLDER_FILES_CONFIRMED`.
    fn expand_folders(
        &self,
        specs: Vec<JobSpec>,
        client: ClientKind,
    ) -> Result<(Vec<JobSpec>, Vec<PathBuf>), Refused> {
        let mut out = Vec::with_capacity(specs.len());
        let mut roots = Vec::new();
        let offered = |d, t| self.targets(d).contains(&t);
        for spec in specs {
            let contents = spec.options.get("contents").and_then(|v| v.as_str());
            let (Op::Convert, Some(c)) = (spec.op, contents) else {
                out.push(spec);
                continue;
            };
            let category =
                folder::parse_contents(c).ok_or_else(|| Refused::from(format!("unknown contents `{c}`")))?;
            let recursive = spec
                .options
                .get("recursive")
                .and_then(|v| v.as_bool())
                .unwrap_or(self.live().recursive_folders);
            let base = self.live().output_base;
            let place =
                output::Out { base: base.as_deref(), fallback: self.inner.cfg.fallback_dir.as_deref() };
            let confirmed = client == ClientKind::App
                && spec.options.get("many_files").and_then(|v| v.as_bool()).unwrap_or(false);
            let limit = if confirmed { folder::MAX_FOLDER_FILES_CONFIRMED } else { folder::MAX_FOLDER_FILES };
            match folder::expand_in(&spec, category, recursive, place, &offered, limit) {
                Ok(expanded) => {
                    for e in expanded {
                        out.extend(e.jobs);
                        roots.push(e.root);
                    }
                }
                Err(e) => {
                    for r in &roots {
                        folder::prune_empty(r); // an earlier folder of this request
                    }
                    return Err(e);
                }
            }
        }
        Ok((out, roots))
    }

    /// `clear_history`: delete finished jobs from the history (queued/running stay).
    pub fn clear_history(&self) -> usize {
        self.inner.history.as_ref().map_or(0, history::History::clear_finished)
    }

    /// Cancel one job, or all. Returns how many were active.
    pub fn cancel(&self, id: Option<JobId>, all: bool) -> usize {
        let mut queued = Vec::new();
        let mut n = 0;
        for (jid, e) in lock(&self.inner.jobs).iter() {
            if (all || Some(*jid) == id) && !e.state.is_terminal() {
                e.cancel.cancel();
                n += 1;
                if e.state == JobState::Queued {
                    queued.push(*jid);
                }
            }
        }
        // Queued jobs end right away (the dispatcher skips them later). Running ones end when
        // their worker has been stopped and cleaned up.
        for jid in queued {
            self.finish(HelperMsg::failed(jid, ErrorCode::Cancelled, Some("cancelled while queued".into())));
        }
        n
    }

    /// Queued and running jobs.
    pub fn status(&self) -> Vec<JobStatus> {
        lock(&self.inner.jobs)
            .iter()
            .map(|(id, e)| JobStatus {
                job_id: *id,
                state: e.state,
                inputs: e.inputs.clone(),
                percent: e.percent,
            })
            .collect()
    }

    /// Conversion targets offered for `d` (matrix pairs this build can produce).
    pub fn targets(&self, d: spindle_core::Detected) -> Vec<Format> {
        let offer = self.inner.cfg.offer;
        spindle_core::convert_targets(d, spindle_platform::capabilities())
            .into_iter()
            .filter(|t| offer(d, *t))
            .collect()
    }

    /// Number of queued + running jobs (idle detection).
    pub fn active(&self) -> usize {
        lock(&self.inner.jobs).len()
    }

    fn set_state(&self, id: JobId, state: JobState, percent: Option<f32>) {
        if let Some(e) = lock(&self.inner.jobs).get_mut(&id) {
            e.state = state;
            if percent.is_some() {
                e.percent = percent;
            }
        }
    }

    /// The GPU encoder for a video encode to `target`: H.264 (AV1 for WebM) from the probe.
    /// `None` for other targets, when GPUs are off, or nothing works.
    async fn gpu_encoder_for(&self, target: Option<&str>) -> Option<String> {
        use spindle_core::gpu::VideoCodec;
        let cfg = &self.inner.cfg;
        let target = Format::from_name(target?)?;
        if !cfg.gpu || target.category() != Category::Video || target == Format::Gif {
            return None;
        }
        let codec = if target == Format::WebM { VideoCodec::Av1 } else { VideoCodec::H264 };
        let report = self
            .inner
            .gpu
            .get_or_init(|| async {
                let (exe, cache) = (cfg.worker_exe.clone(), cfg.gpu_cache.clone());
                let r = tokio::task::spawn_blocking(move || gpu::report(&exe, cache.as_deref(), false))
                    .await
                    .unwrap_or_else(|e| spindle_core::gpu::GpuReport {
                        fingerprint: String::new(),
                        encoders: Vec::new(),
                        error: Some(format!("probe task: {e}")),
                    });
                if let Some(e) = &r.error {
                    eprintln!("spindle helper: GPU probe failed ({e}); encoding on the CPU");
                }
                Mutex::new(r)
            })
            .await;
        lock(report).best(codec).map(|e| e.encoder.clone())
    }

    fn finish(&self, msg: HelperMsg) {
        if let HelperMsg::Done { gpu_failed: Some(g), .. } = &msg
            && let Some(report) = self.inner.gpu.get()
        {
            eprintln!("spindle helper: GPU encoder {g} failed in a job; not used until the next probe");
            lock(report).mark_failed(g, "failed during a job");
        }
        let id = match &msg {
            HelperMsg::Done { job_id, .. } | HelperMsg::Failed { job_id, .. } => *job_id,
            _ => unreachable!("finish takes done/failed"),
        };
        // Exactly one final event per job, whoever gets here first.
        let Some(entry) = lock(&self.inner.jobs).remove(&id) else { return };
        if let Some(h) = &self.inner.history {
            h.finished(&msg);
        }
        if let Some(batch) = &entry.batch {
            let (notices, finished_roots) = batch_notices(batch, &entry.inputs, &msg);
            for r in finished_roots {
                folder::prune_empty(&r);
            }
            let quiet = lock(batch).app && self.inner.app_focused.load(std::sync::atomic::Ordering::Relaxed);
            for n in notices.into_iter().filter(|_| !quiet) {
                self.notify(n);
            }
        }
        self.emit(msg);
    }

    fn notify(&self, n: Notice) {
        self.inner.cfg.notify.send(n, false);
    }

    fn timeout_for(&self, pool: Pool, bytes: u64) -> Duration {
        let c = &self.inner.cfg;
        let gb = bytes as f64 / 1e9;
        match pool {
            Pool::Remux | Pool::VideoCpu | Pool::VideoGpu => c.video_base + c.video_per_gb.mul_f64(gb),
            Pool::Archive => c.other_timeout + c.archive_per_gb.mul_f64(gb),
            _ => c.other_timeout,
        }
    }

    async fn run_job(&self, q: Queued, _permits: (OwnedSemaphorePermit, OwnedSemaphorePermit)) {
        let Queued { id, spec, pool, bytes, cancel, need, .. } = q;
        let failed = |code: ErrorCode, detail: String| HelperMsg::failed(id, code, Some(detail));
        {
            // Leave Queued under the same lock `cancel` checks: from here on a cancel is
            // reported by this task, after its `.part` and scratch are gone (else `cancel`
            // reports a queued job at once while we are still creating them).
            let mut jobs = lock(&self.inner.jobs);
            match jobs.get_mut(&id) {
                Some(e) if !cancel.is_cancelled() => e.state = JobState::Running,
                _ => return, // cancelled during the hand-off; `cancel` already reported it
            }
        }
        let cfg = &self.inner.cfg;
        let mut spec = spec;
        // 2. The output name: an empty `.part` the worker may write into (and nothing else).
        let live = self.live();
        let out = output::Out { base: live.output_base.as_deref(), fallback: cfg.fallback_dir.as_deref() };
        let pending = match output::prepare_in(&spec, out, spindle_platform::PATH_RULES) {
            Ok(p) => p,
            Err(e) => return self.finish(failed(e.code(), format!("output: {e}"))),
        };
        if let Some(p) = &pending {
            if let Some(h) = &self.inner.history {
                h.partial(id, p.part());
            }
            spec.options.insert(
                "output".into(),
                serde_json::to_value(WirePath(p.part().to_owned())).unwrap_or_default(),
            );
        }
        // The job's own scratch folder (TMPDIR), emptied for a retry, deleted at the end.
        let scratch = match &cfg.scratch_dir {
            Some(base) => match output::Scratch::create(base, &id.to_string()) {
                Ok(s) => {
                    if let Some(h) = &self.inner.history {
                        h.partial(id, s.path());
                    }
                    Some(s)
                }
                Err(e) => {
                    discard(pending).await;
                    return self.finish(failed(ErrorCode::IoError, format!("scratch folder: {e}")));
                }
            },
            None => None,
        };
        let scratch = ScratchGuard(scratch);
        // 3. Disk space for this job, on top of what running jobs reserved.
        let need = need.unwrap_or_else(|| estimate(&spec, bytes));
        let dir = match &pending {
            Some(p) => p.part().parent().map(Path::to_path_buf).unwrap_or_else(|| output_dir(&spec)),
            None => output_dir(&spec),
        };
        let free = cfg.fake_free_space.or_else(|| spindle_platform::free_space(&dir));
        let refused = free.and_then(|free| lock(&self.inner.ledger).reserve(need, free).err());
        if let Some(e) = refused {
            discard(pending).await;
            return self.finish(failed(ErrorCode::OutOfSpace, e.to_string()));
        }
        let _reservation = Release { helper: self.clone(), bytes: if free.is_some() { need } else { 0 } };

        // 4. Run, retrying once on a crash.
        let deadline = Instant::now() + self.timeout_for(pool, bytes);
        if spec.op == Op::Extract && !spec.options.contains_key("caps") {
            spec.options.insert("caps".into(), serde_json::to_value(live.caps).unwrap_or_default());
        }
        // The preset: the job's own (app/CLI `--quality`) if valid, else the setting.
        if matches!(spec.op, Op::Convert | Op::Compress)
            && spindle_core::settings::Quality::of(&spec.options).is_none()
        {
            spec.options.insert("quality".into(), live.quality.as_str().into());
        }
        if spec.op == Op::Convert
            && !spec.options.contains_key("gpu_encoder")
            && let Some(g) = self.gpu_encoder_for(spec.target.as_deref()).await
        {
            spec.options.insert("gpu_encoder".into(), g.into());
        }
        // Converted files keep the source's modification time.
        let mtime = match spec.op {
            Op::Convert => spec.inputs.first().and_then(|p| std::fs::metadata(&p.0).ok()?.modified().ok()),
            _ => None,
        };
        let timeout = self.timeout_for(pool, bytes);
        let sb = sandbox_spec(&spec, pending.as_ref(), scratch.path(), &live, pool, timeout);
        spec.options.insert("sandbox".into(), serde_json::to_value(&sb).unwrap_or_default());
        // Office documents run in that app's warm host instead of a one-job worker.
        let office_app = match (spec.op, pool) {
            (Op::Convert, Pool::Docs) => {
                spec.inputs.first().and_then(|p| ext_format(&p.0)).and_then(cfg.office_engine)
            }
            _ => None,
        };
        let wj = WorkerJob { job_id: id, job: spec };
        let mut last_crash = String::new();
        if cancel.is_cancelled() {
            discard(pending).await;
            return self.finish(failed(ErrorCode::Cancelled, "cancelled".into()));
        }
        if let Some(h) = &self.inner.history {
            h.running(id);
        }
        for attempt in 1..=2 {
            if attempt > 1
                && let Some(p) = &pending
                && let Err(e) = p.reset()
            {
                discard(pending).await;
                return self
                    .finish(failed(ErrorCode::IoError, format!("emptying the output for a retry: {e}")));
            }
            if attempt > 1
                && let Some(s) = &scratch.0
                && let Err(e) = s.reset()
            {
                discard(pending).await;
                return self.finish(failed(ErrorCode::IoError, format!("emptying scratch for a retry: {e}")));
            }
            self.set_state(id, JobState::Running, Some(0.0));
            self.emit(HelperMsg::Progress {
                job_id: id,
                state: JobState::Running,
                percent: Some(0.0),
                speed: None,
                eta_s: None,
            });
            let name = format!("{id}-{attempt}");
            let ran = match office_app {
                Some(app) => self.run_office(app, &wj, &cancel, deadline).await,
                None => self.run_worker(&wj, &name, &sb, scratch.path(), &cancel, deadline).await,
            };
            match ran {
                Attempt::Finished(msg) => return self.finish(settle(id, pending, msg, mtime).await),
                Attempt::Cancelled => {
                    discard(pending).await;
                    return self.finish(failed(ErrorCode::Cancelled, "cancelled".into()));
                }
                Attempt::TimedOut => {
                    discard(pending).await;
                    let limit = self.timeout_for(pool, bytes).as_secs();
                    return self.finish(failed(ErrorCode::Timeout, format!("stopped after {limit} s")));
                }
                Attempt::Crashed(why) => last_crash = format!("attempt {attempt}: {why}"),
                Attempt::Limit(hit) => {
                    discard(pending).await;
                    let (code, detail) = match hit {
                        spindle_platform::LimitHit::Memory => (
                            ErrorCode::WorkerCrash,
                            format!("memory limit reached ({} MB)", sb.memory_bytes / sandbox::MB),
                        ),
                        spindle_platform::LimitHit::CpuTime => {
                            (ErrorCode::Timeout, format!("CPU-time limit reached ({} s)", sb.cpu_secs))
                        }
                    };
                    return self.finish(failed(code, detail));
                }
            }
        }
        discard(pending).await;
        self.finish(failed(ErrorCode::WorkerCrash, last_crash));
    }

    /// Spawn one worker and follow it to the end.
    async fn run_worker(
        &self,
        wj: &WorkerJob,
        name: &str,
        limits: &sandbox::Spec,
        scratch: Option<&Path>,
        cancel: &CancellationToken,
        deadline: Instant,
    ) -> Attempt {
        let cfg = &self.inner.cfg;
        let mut std_cmd = std::process::Command::new(&cfg.worker_exe);
        if let Some(dir) = scratch {
            // Temp files, and GPU drivers' shader/kernel caches, land in the job's scratch.
            for var in ["TMPDIR", "TMP", "TEMP", "MESA_SHADER_CACHE_DIR", "CUDA_CACHE_PATH"] {
                std_cmd.env(var, dir);
            }
        }
        std_cmd
            .arg("--worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Stdin stays open while the job runs; closing it is the stop request (all OSes).
            .env("SPINDLE_STOP_ON_EOF", "1")
            // SVT-AV1 logs to stderr itself (not via FFmpeg); errors only.
            .env("SVT_LOG", "1")
            .envs(cfg.worker_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        spindle_platform::hide_window(&mut std_cmd);
        // Held until the worker has been waited for (its cgroup goes with it).
        let mut confined = if cfg.confine {
            spindle_platform::confine(&mut std_cmd, name, limits)
        } else {
            spindle_platform::Confined::default()
        };
        let mut cmd = Command::from(std_cmd);
        cmd.kill_on_drop(true);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Attempt::Crashed(format!("spawn {}: {e}", cfg.worker_exe.display())),
        };
        // Before the job (and so any user file) reaches it.
        let _registered = WorkerPid::new(self, child.id());
        // Windows: the worker waits suspended until it is in its Job Object.
        if let Err(e) = confined.started(child.id()) {
            eprintln!("spindle helper: worker limits not applied: {e}");
        }
        let mut stdin = child.stdin.take();
        if let Some(pipe) = stdin.as_mut() {
            let line = to_line(wj);
            // A worker that dies before reading shows up below as a crash.
            let _ = pipe.write_all(line.as_bytes()).await;
        }
        let stderr_tail = Arc::new(Mutex::new(VecDeque::<String>::new()));
        if let Some(err) = child.stderr.take() {
            let tail = stderr_tail.clone();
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
        let stdout = child.stdout.take().expect("piped");
        let mut lines = BufReader::new(stdout).lines();
        let mut last: Option<HelperMsg> = None;
        let id = wj.job_id;
        let (started, in_bytes) = (Instant::now(), input_bytes(&wj.job));

        let ended = loop {
            tokio::select! {
                _ = cancel.cancelled() => break Some(Attempt::Cancelled),
                _ = tokio::time::sleep_until(deadline) => break Some(Attempt::TimedOut),
                r = tokio::time::timeout(cfg.silence, lines.next_line()) => match r {
                    Err(_) => break Some(Attempt::Crashed(format!("no output for {} s", cfg.silence.as_secs()))),
                    Ok(Ok(Some(line))) => match from_line::<HelperMsg>(&line) {
                        Ok(HelperMsg::Progress { percent, mut speed, mut eta_s, .. }) => {
                            if speed.is_none() && eta_s.is_none() {
                                (speed, eta_s) = rate(started.elapsed(), percent, in_bytes);
                            }
                            self.set_state(id, JobState::Running, percent);
                            self.emit(HelperMsg::Progress { job_id: id, state: JobState::Running, percent, speed, eta_s });
                        }
                        Ok(m @ (HelperMsg::Done { .. } | HelperMsg::Failed { .. })) => last = Some(m),
                        Ok(_) => {}
                        Err(e) => break Some(Attempt::Crashed(format!("bad worker output {line:?}: {e}"))),
                    },
                    Ok(Ok(None)) | Ok(Err(_)) => break None, // stdout closed: worker is exiting
                },
            }
        };
        if let Some(a) = ended {
            self.stop(&mut child, stdin.take()).await;
            // A worker that stops cleanly on cancel (extraction keeps finished files) ends with
            // `failed{cancelled}`: prefer that over our own, so its files get placed.
            let mut graceful = None;
            while let Ok(Ok(Some(line))) =
                tokio::time::timeout(Duration::from_millis(500), lines.next_line()).await
            {
                if let Ok(m @ HelperMsg::Failed { .. }) = from_line::<HelperMsg>(&line)
                    && matches!(a, Attempt::Cancelled)
                {
                    graceful = Some(m);
                }
            }
            return graceful.map(Attempt::Finished).unwrap_or(a);
        }
        let status = match tokio::time::timeout(cfg.silence, child.wait()).await {
            Ok(Ok(s)) => s,
            _ => {
                self.stop(&mut child, stdin.take()).await;
                return Attempt::Crashed("closed its output but did not exit".into());
            }
        };
        match (status.code(), last) {
            (Some(0), Some(m @ HelperMsg::Done { .. })) => Attempt::Finished(m),
            (Some(1), Some(m @ HelperMsg::Failed { .. })) => Attempt::Finished(m),
            _ if let Some(hit) = confined.limit_hit(&status) => Attempt::Limit(hit),
            (_, _) => {
                let tail: Vec<String> = lock(&stderr_tail).iter().cloned().collect();
                Attempt::Crashed(format!("exit {status}; stderr: {}", tail.join(" | ")))
            }
        }
    }

    /// Ask the worker to stop (close its stdin, plus SIGTERM where there is one); kill it if
    /// it is still there after the grace period.
    async fn stop(&self, child: &mut Child, stdin: Option<tokio::process::ChildStdin>) {
        drop(stdin);
        if let Some(pid) = child.id() {
            spindle_platform::request_stop(pid);
        }
        if tokio::time::timeout(self.inner.cfg.stop_grace, child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    }
}

/// Why `submit` refused a whole request: one line for the user, plus a reason a client can
/// act on (`Refusal::TooManyFiles`: the app asks, then resends with `options.many_files`).
#[derive(Debug, Clone, PartialEq)]
pub struct Refused {
    pub message: String,
    pub reason: Option<spindle_core::protocol::Refusal>,
}

impl From<String> for Refused {
    fn from(message: String) -> Self {
        Refused { message, reason: None }
    }
}

/// What `submit` queued: ids and first inputs, in request order.
#[derive(Debug, Clone)]
pub struct Submitted {
    pub ids: Vec<JobId>,
    pub inputs: Vec<WirePath>,
}

/// Releases a job's disk reservation when the job ends, whatever the outcome.
struct Release {
    helper: Helper,
    bytes: u64,
}

impl Drop for Release {
    fn drop(&mut self) {
        lock(&self.helper.inner.ledger).release(self.bytes);
    }
}

/// Account one finished job of a batch; returns the notifications it causes and, when the
/// batch is over, its folder-job output folders (to prune if empty).
fn batch_notices(batch: &Mutex<Batch>, inputs: &[WirePath], msg: &HelperMsg) -> (Vec<Notice>, Vec<PathBuf>) {
    let mut b = lock(batch);
    let mut out = Vec::new();
    b.left -= 1;
    match msg {
        HelperMsg::Done { output, .. } => b.outputs.push(output.0.clone()),
        HelperMsg::Failed { code, .. } => {
            let inputs: Vec<PathBuf> = inputs.iter().map(|p| p.0.clone()).collect();
            if let Some(n) = notice::failed(b.op, &inputs, *code) {
                b.failed += 1;
                if b.failed <= notice::MAX_FAILURE_NOTICES {
                    out.push(n);
                }
            }
        }
        _ => {}
    }
    let mut roots = Vec::new();
    if b.left == 0 {
        out.extend(notice::batch_done(
            b.op,
            b.target.as_deref(),
            &b.outputs,
            b.total,
            &b.roots,
            b.fallback.as_deref(),
        ));
        if b.failed > notice::MAX_FAILURE_NOTICES {
            out.push(notice::more_failed(b.op, b.failed - notice::MAX_FAILURE_NOTICES));
        }
        roots = std::mem::take(&mut b.roots);
    }
    if !b.notify {
        out.clear();
    }
    (out, roots)
}

/// What the worker may read: its inputs; for Markdown -> PDF also the Markdown file's folder
/// (and below), for the images it links to.
fn sandbox_reads(spec: &JobSpec) -> Vec<WirePath> {
    let mut reads = spec.inputs.clone();
    if spec.op == Op::Convert && spec.target.as_deref().and_then(Format::from_name) == Some(Format::Pdf) {
        for input in &spec.inputs {
            if ext_format(&input.0) == Some(Format::Md)
                && let Some(dir) = input.0.parent().filter(|d| !d.as_os_str().is_empty())
            {
                reads.push(WirePath(dir.to_owned()));
            }
        }
    }
    reads
}

/// What the worker may touch: read its inputs, write its `.part` and scratch; memory by pool,
/// CPU time from the wall-clock timeout.
fn sandbox_spec(
    spec: &JobSpec,
    pending: Option<&output::Pending>,
    scratch: Option<&Path>,
    live: &Live,
    pool: Pool,
    timeout: Duration,
) -> sandbox::Spec {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let memory_bytes = match pool {
        Pool::Remux | Pool::VideoCpu | Pool::VideoGpu => live.video_worker_memory,
        _ => live.worker_memory,
    };
    sandbox::Spec {
        reads: sandbox_reads(spec),
        writes: pending.map(|p| WirePath(p.part().to_owned())).into_iter().collect(),
        scratch: scratch.map(|s| WirePath(s.to_owned())),
        memory_bytes,
        cpu_secs: sandbox::cpu_cap(timeout.as_secs(), cores),
        extra_processes: 0,
    }
}

/// Owns a job's scratch folder; deletes it off the async threads when the job ends.
struct ScratchGuard(Option<output::Scratch>);

impl ScratchGuard {
    fn path(&self) -> Option<&Path> {
        self.0.as_ref().map(output::Scratch::path)
    }
}

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        if let Some(s) = self.0.take() {
            tokio::task::spawn_blocking(move || drop(s));
        }
    }
}

/// Delete an uncommitted output (blocking IO, retried on Windows: off the async threads).
async fn discard(pending: Option<output::Pending>) {
    if pending.is_some() {
        let _ = tokio::task::spawn_blocking(move || drop(pending)).await;
    }
}

/// "kept 12 of 40 files in <dest>": `n` placed by us, the total from the worker's
/// "kept N of M files" (archives with an index; without one: "kept 12 files in <dest>").
fn kept_detail(n: u64, worker: Option<&str>, dest: &Path) -> String {
    let total = worker
        .and_then(|d| d.find(" of ").map(|i| &d[i + 4..]))
        .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok());
    let files = |k: u64| if k == 1 { "file" } else { "files" };
    match total {
        Some(m) => format!("kept {n} of {m} {} in {}", files(m), dest.display()),
        None => format!("kept {n} {} in {}", files(n), dest.display()),
    }
}

/// Turn the worker's final message into the job's: commit the output on `done` (the reported
/// `.part` becomes the final path); on `failed` delete it, except that a cancelled extraction
/// keeps its finished files.
async fn settle(
    id: JobId,
    pending: Option<output::Pending>,
    msg: HelperMsg,
    mtime: Option<std::time::SystemTime>,
) -> HelperMsg {
    let Some(pending) = pending else { return msg };
    let r = tokio::task::spawn_blocking(move || match msg {
        HelperMsg::Done { job_id, output, duration_ms, in_bytes, out_bytes, method, gpu_failed } => {
            match pending.commit(&output.0, mtime) {
                Ok(dest) => HelperMsg::Done {
                    job_id,
                    output: dest.into(),
                    duration_ms,
                    in_bytes,
                    out_bytes,
                    method,
                    gpu_failed,
                },
                Err(e) => HelperMsg::failed(job_id, e.code(), Some(format!("saving the output: {e}"))),
            }
        }
        HelperMsg::Failed { job_id, code: ErrorCode::Cancelled, detail, .. } if pending.is_dir() => {
            match pending.keep_finished() {
                Ok(Some((dest, n))) => HelperMsg::failed(
                    job_id,
                    ErrorCode::Cancelled,
                    Some(kept_detail(n, detail.as_deref(), &dest)),
                ),
                Ok(None) => HelperMsg::failed(
                    job_id,
                    ErrorCode::Cancelled,
                    Some("cancelled before any file was finished".into()),
                ),
                Err(e) => {
                    HelperMsg::failed(job_id, ErrorCode::Cancelled, Some(format!("placing kept files: {e}")))
                }
            }
        }
        other => other, // `pending` drops here: the `.part` goes
    })
    .await;
    r.unwrap_or_else(|e| {
        HelperMsg::failed(id, ErrorCode::IoError, Some(format!("finishing the output: {e}")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_extraction_detail_keeps_the_total() {
        let dest = Path::new("out");
        let worker = "cancelled during extraction: kept 2997 of 3000 files";
        assert_eq!(
            kept_detail(2997, Some(worker), dest),
            format!("kept 2997 of 3000 files in {}", dest.display())
        );
        let no_index = "cancelled during extraction: kept 5 files";
        assert_eq!(kept_detail(5, Some(no_index), dest), format!("kept 5 files in {}", dest.display()));
        assert_eq!(kept_detail(1, None, dest), format!("kept 1 file in {}", dest.display()));
    }

    #[test]
    fn speed_and_eta_from_percent() {
        let s = Duration::from_secs;
        // 25% of 100 MB in 10 s: 2.5 MB/s, 30 s to go.
        let (speed, eta) = rate(s(10), Some(25.0), 100_000_000);
        assert_eq!((speed.map(|v| v.round() as u64), eta), (Some(2_500_000), Some(30)));
        // Too early, no percent, finished, or nothing to measure the speed by.
        assert_eq!(rate(Duration::from_millis(1500), Some(50.0), 10), (None, None));
        assert_eq!(rate(s(5), Some(0.5), 10), (None, None));
        assert_eq!(rate(s(5), None, 10), (None, None));
        assert_eq!(rate(s(5), Some(100.0), 10), (None, None));
        assert_eq!(rate(s(4), Some(50.0), 0), (None, Some(4)));
    }

    fn spec(op: Op, inputs: &[&str], target: Option<&str>) -> JobSpec {
        JobSpec {
            op,
            inputs: inputs.iter().map(|p| PathBuf::from(p).into()).collect(),
            target: target.map(str::to_owned),
            options: serde_json::Map::new(),
            tool: None,
            params: None,
        }
    }

    #[test]
    fn markdown_to_pdf_may_read_its_folder() {
        let job = |input: &str, target: &str| JobSpec {
            op: Op::Convert,
            inputs: vec![WirePath(PathBuf::from(input))],
            target: Some(target.into()),
            options: Default::default(),
            tool: None,
            params: None,
        };
        let docs = PathBuf::from("docs");
        let reads = sandbox_reads(&job("docs/report.md", "pdf"));
        assert_eq!(reads, vec![WirePath(docs.join("report.md")), WirePath(docs.clone())]);
        // Everything else reads only its input.
        assert_eq!(sandbox_reads(&job("docs/report.md", "html")).len(), 1);
        assert_eq!(sandbox_reads(&job("docs/notes.txt", "pdf")).len(), 1);
        assert_eq!(sandbox_reads(&job("photos/a.png", "pdf")).len(), 1);
    }

    #[test]
    fn pools_by_kind() {
        assert_eq!(pool_for(&spec(Op::Convert, &["a.png"], Some("webp"))), Pool::PerCore);
        assert_eq!(pool_for(&spec(Op::Convert, &["a.MKV"], Some("mp4"))), Pool::Remux);
        assert_eq!(pool_for(&spec(Op::Convert, &["a.mp4"], Some("mp3"))), Pool::PerCore);
        assert_eq!(pool_for(&spec(Op::Convert, &["a.mp4"], Some("gif"))), Pool::VideoCpu);
        assert_eq!(pool_for(&spec(Op::Convert, &["a.gif"], Some("mp4"))), Pool::VideoCpu);
        // Built-in document pairs are per-core work; Office pairs wait for an Office instance.
        assert_eq!(pool_for(&spec(Op::Convert, &["a.csv"], Some("xlsx"))), Pool::PerCore);
        assert_eq!(pool_for(&spec(Op::Convert, &["a.xls"], Some("csv"))), Pool::PerCore);
        assert_eq!(pool_for(&spec(Op::Convert, &["a.docx"], Some("pdf"))), Pool::Docs);
        assert_eq!(pool_for(&spec(Op::Convert, &["a.xlsx"], Some("pdf"))), Pool::Docs);
        assert_eq!(pool_for(&spec(Op::Extract, &["a.tar.gz"], None)), Pool::Archive);
        assert_eq!(ext_format(Path::new("/x/b.TAR.ZST")), Some(Format::Zstd));
    }

    #[test]
    fn convert_and_extract_split_per_file() {
        assert_eq!(split(spec(Op::Convert, &["a.png", "b.png"], Some("jpg"))).len(), 2);
        assert_eq!(split(spec(Op::Extract, &["a.zip", "b.zip"], None)).len(), 2);
        assert_eq!(split(spec(Op::Compress, &["a", "b"], Some("zip"))).len(), 1);
    }

    #[test]
    fn timeouts_follow_the_spec() {
        let h = Helper::new(Config::new(PathBuf::from("spindle")));
        assert_eq!(h.timeout_for(Pool::PerCore, 5_000_000_000), Duration::from_secs(120));
        assert_eq!(h.timeout_for(Pool::Remux, 2_000_000_000), Duration::from_secs(600 + 240));
        assert_eq!(h.timeout_for(Pool::Archive, 10_000_000_000), Duration::from_secs(120 + 600));
    }
}
