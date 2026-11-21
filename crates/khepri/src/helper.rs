//! `khepri --helper`: the per-session helper process (started on demand by any frontend).

use khepri_helper::server::{ServerConfig, serve};
use khepri_helper::{Config, Helper};
use std::process::ExitCode;
use std::time::Duration;

/// `CLAUDE.md`: exit after 5 min idle (settings: step 9).
const IDLE: Duration = Duration::from_secs(300);

fn idle() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("KHEPRI_IDLE_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    IDLE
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
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("khepri helper: runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = rt.block_on(async {
        let mut cfg = Config::new(exe);
        cfg.history = khepri_platform::state_dir().map(|d| d.join("history.db"));
        // Debug builds: tests fake the free space (workers read the same variable).
        #[cfg(debug_assertions)]
        {
            cfg.fake_free_space = std::env::var("KHEPRI_FAKE_FREE_SPACE").ok().and_then(|v| v.parse().ok());
        }
        let helper = Helper::new(cfg);
        serve(helper, ServerConfig { endpoint: endpoint.clone(), idle: idle() }).await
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
