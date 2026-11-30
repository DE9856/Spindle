//! `khepri --helper`: the per-session helper process (started on demand by any frontend).

use khepri_core::settings::Settings;
use khepri_helper::server::{ServerConfig, serve};
use khepri_helper::{Config, Helper, Notify};
use std::process::ExitCode;
use std::time::Duration;

/// Idle exit from the settings (default 5 min); tests shorten it with `KHEPRI_IDLE_MS`.
fn idle(settings: &Settings) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("KHEPRI_IDLE_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(settings.idle_timeout_s)
}

/// Where notifications go. Debug builds with an overridden state dir (every test sets one) log
/// them to `<state>/notifications.jsonl` instead: tests never pop up on the desktop.
pub fn notify_config() -> Notify {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("KHEPRI_STATE_DIR") {
        let dir = std::path::PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        return Notify::Log(dir.join("notifications.jsonl"));
    }
    Notify::Desktop
}

pub fn run() -> ExitCode {
    // `khepri --helper [--socket PATH]`: clients that start the helper pass their endpoint.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(2).collect();
    let explicit = match args.as_slice() {
        [] => None,
        [flag, path] if flag == "--socket" => Some(std::path::PathBuf::from(path)),
        _ => {
            eprintln!("usage: khepri --helper [--socket PATH]");
            return ExitCode::from(2);
        }
    };
    let endpoint = match explicit.map(Ok).unwrap_or_else(khepri_platform::ipc_endpoint) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("khepri helper: {e}");
            return ExitCode::FAILURE;
        }
    };
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("khepri helper: own path: {e}");
            return ExitCode::FAILURE;
        }
    };
    // The helper only routes messages and waits on workers: two threads are plenty, and each
    // thread costs memory (stack, malloc arena) for the whole session.
    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("khepri helper: runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Read once at start; a changed file applies to the next helper (after idle exit).
    let (settings, problem) = khepri_platform::load_settings();
    if let Some(p) = problem {
        eprintln!("khepri helper: settings ignored ({p})");
    }
    let result = rt.block_on(async {
        let mut cfg = Config::new(exe);
        if settings.max_parallel_jobs > 0 {
            cfg.max_parallel = settings.max_parallel_jobs;
        }
        cfg.recursive_folders = settings.recursive_folders;
        cfg.caps = settings.extraction;
        cfg.quality = settings.quality;
        cfg.fallback_dir = khepri_platform::downloads_dir().map(|d| d.join("Khepri"));
        cfg.history = khepri_platform::state_dir().map(|d| d.join("history.db"));
        // Debug builds: tests fake the free space (workers read the same variable).
        #[cfg(debug_assertions)]
        {
            cfg.fake_free_space = std::env::var("KHEPRI_FAKE_FREE_SPACE").ok().and_then(|v| v.parse().ok());
        }
        cfg.notify = notify_config();
        cfg.offer = khepri_engines::built;
        // Debug builds: tests can turn GPU encoders off (`KHEPRI_NO_GPU=1`).
        cfg.gpu = !(cfg!(debug_assertions) && std::env::var_os("KHEPRI_NO_GPU").is_some());
        cfg.gpu_cache = khepri_platform::state_dir().map(|d| d.join("gpu.json"));
        cfg.scratch_dir = khepri_platform::state_dir().map(|d| d.join("scratch"));
        cfg.confine = true;
        let ram = khepri_platform::total_memory();
        cfg.worker_memory = khepri_core::sandbox::memory_cap(settings.worker_memory_mb, ram);
        cfg.video_worker_memory = khepri_core::sandbox::memory_cap(settings.video_worker_memory_mb, ram);
        let helper = Helper::new(cfg);
        serve(helper, ServerConfig { endpoint: endpoint.clone(), idle: idle(&settings) }).await
    });
    match result {
        // Ok(false): another helper already serves this session, which is fine.
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("khepri helper: {}: {e}", endpoint.display());
            ExitCode::FAILURE
        }
    }
}
