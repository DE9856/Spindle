//! `spindle --helper`: the per-session helper process (started on demand by any frontend).

use spindle_helper::server::{ServerConfig, serve};
use spindle_helper::{Config, Helper, Notify};
use std::process::ExitCode;

/// Where notifications go. Debug builds with an overridden state dir (every test sets one) log
/// them to `<state>/notifications.jsonl` instead: tests never pop up on the desktop.
pub fn notify_config() -> Notify {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("SPINDLE_STATE_DIR") {
        let dir = std::path::PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&dir);
        return Notify::Log(dir.join("notifications.jsonl"));
    }
    Notify::Desktop
}

pub fn run() -> ExitCode {
    // `spindle --helper [--socket PATH]`: clients that start the helper pass their endpoint.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(2).collect();
    let explicit = match args.as_slice() {
        [] => None,
        [flag, path] if flag == "--socket" => Some(std::path::PathBuf::from(path)),
        _ => {
            eprintln!("usage: spindle --helper [--socket PATH]");
            return ExitCode::from(2);
        }
    };
    let endpoint = match explicit.map(Ok).unwrap_or_else(spindle_platform::ipc_endpoint) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("spindle helper: {e}");
            return ExitCode::FAILURE;
        }
    };
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("spindle helper: own path: {e}");
            return ExitCode::FAILURE;
        }
    };
    // The helper only routes messages and waits on workers: two threads are plenty, and each
    // thread costs memory (stack, malloc arena) for the whole session.
    let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("spindle helper: runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    // Read at start; the app sends `reload_settings` after saving (applies to new jobs).
    let (settings, problem) = spindle_platform::load_settings();
    if let Some(p) = problem {
        eprintln!("spindle helper: settings ignored ({p})");
    }
    // The installed menu follows what this machine can do now (Office installed or removed,
    // a new version). Off the start-up path: registry/cache writes only when it changed.
    std::thread::spawn(|| {
        let refreshed = spindle_platform::menu::menu_exe()
            .and_then(|exe| spindle_platform::menu::refresh(&exe, &crate::dump_targets()));
        if let Err(e) = refreshed {
            eprintln!("spindle helper: menu refresh: {e}");
        }
    });
    let result = rt.block_on(async {
        let mut cfg = Config::new(exe);
        if settings.max_parallel_jobs > 0 {
            cfg.max_parallel = settings.max_parallel_jobs;
        }
        cfg.recursive_folders = settings.recursive_folders;
        cfg.caps = settings.extraction;
        cfg.quality = settings.quality;
        cfg.fallback_dir = spindle_platform::downloads_dir().map(|d| d.join("Spindle"));
        cfg.output_base = spindle_helper::output_base(&settings, cfg.fallback_dir.as_deref());
        cfg.history = spindle_platform::state_dir().map(|d| d.join("history.db"));
        // Debug builds: tests fake the free space (workers read the same variable).
        #[cfg(debug_assertions)]
        {
            cfg.fake_free_space = std::env::var("SPINDLE_FAKE_FREE_SPACE").ok().and_then(|v| v.parse().ok());
        }
        cfg.notify = notify_config();
        cfg.offer = crate::can_offer;
        cfg.office_engine =
            |f| spindle_platform::office().engine_for(f).filter(|a| spindle_engines::office::built_for(*a));
        cfg.office_idle = std::time::Duration::from_secs(settings.office_idle_s);
        // Debug builds: tests can turn GPU encoders off (`SPINDLE_NO_GPU=1`).
        cfg.gpu = !(cfg!(debug_assertions) && std::env::var_os("SPINDLE_NO_GPU").is_some());
        cfg.gpu_cache = spindle_platform::state_dir().map(|d| d.join("gpu.json"));
        cfg.scratch_dir = spindle_platform::state_dir().map(|d| d.join("scratch"));
        cfg.confine = true;
        let ram = spindle_platform::total_memory();
        cfg.worker_memory = spindle_core::sandbox::memory_cap(settings.worker_memory_mb, ram);
        cfg.video_worker_memory = spindle_core::sandbox::memory_cap(settings.video_worker_memory_mb, ram);
        let helper = Helper::new(cfg);
        serve(helper, ServerConfig { endpoint: endpoint.clone(), idle: spindle_helper::idle_for(&settings) })
            .await
    });
    match result {
        // Ok(false): another helper already serves this session, which is fine.
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("spindle helper: {}: {e}", endpoint.display());
            ExitCode::FAILURE
        }
    }
}
