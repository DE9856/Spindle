//! The CLI as a user runs it, through the helper: output, exit codes, enqueue/status/cancel,
//! Ctrl+C. Every test has a private helper (socket + state dir) that exits when idle.

#[path = "../common/mod.rs"]
mod common;

use common::{fixtures, tree};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

struct Session {
    dir: tempfile::TempDir,
    work: tempfile::TempDir,
    env: Vec<(String, String)>,
}

impl Session {
    fn new(extra: &[(&str, &str)]) -> Session {
        let dir = tempfile::tempdir().unwrap();
        let mut env = vec![
            ("KHEPRI_SOCKET".to_owned(), dir.path().join("k.sock").to_string_lossy().into_owned()),
            ("KHEPRI_STATE_DIR".to_owned(), dir.path().join("state").to_string_lossy().into_owned()),
            ("KHEPRI_IDLE_MS".to_owned(), "500".to_owned()),
        ];
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Session { dir, work: tempfile::tempdir().unwrap(), env }
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_khepri"));
        c.current_dir(self.work.path())
            .args(args)
            .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    fn copy(&self, fixture: &str) -> String {
        let name = Path::new(fixture).file_name().unwrap().to_string_lossy().into_owned();
        std::fs::copy(fixtures().join(fixture), self.work.path().join(&name)).unwrap();
        name
    }
    /// Wait for the helper to exit (idle) so the temp dirs can go.
    fn wait_idle(&self) {
        let sock = self.dir.path().join("k.sock");
        let deadline = Instant::now() + Duration::from_secs(5);
        while sock.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn text(o: &Output) -> (String, String) {
    (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

#[test]
fn convert_prints_relative_paths_and_exit_codes() {
    let s = Session::new(&[]);
    let png = s.copy("images/photo.png");
    let o = s.run(&["convert", "--to", "jpg", &png]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(out.starts_with("photo.png -> photo.jpg"), "{out}");
    let o = s.run(&["convert", "--to", "mp4", &png]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o).1.contains("This file type can't be converted to that format."));
    s.wait_idle();
}

#[test]
fn enqueue_returns_at_once_then_status_and_cancel() {
    let s = Session::new(&[("KHEPRI_WORKER_TEST", "slow"), ("KHEPRI_HEARTBEAT_MS", "200")]);
    let png = s.copy("images/photo.png");
    let start = Instant::now();
    let o = s.run(&["enqueue", "--to", "jpg", &png]);
    assert!(o.status.success(), "{}", text(&o).1);
    assert_eq!(text(&o).0.trim(), "Queued 1 job(s).");
    assert!(start.elapsed() < Duration::from_secs(1), "didn't wait for the job: {:?}", start.elapsed());
    let st = text(&s.run(&["status"])).0;
    assert!(st.contains("running") && st.contains("photo.png"), "{st}");
    let o = s.run(&["cancel", "--all"]);
    assert_eq!(text(&o).0.trim(), "Cancelled 1 job(s).");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(text(&s.run(&["status"])).0.trim(), "No jobs.");
    assert_eq!(tree(s.work.path()), ["photo.png"], "cancelled: no output, no .part");
    s.wait_idle();
}

#[test]
fn ctrl_c_cancels_our_jobs_and_exits_130() {
    let s = Session::new(&[("KHEPRI_WORKER_TEST", "slow"), ("KHEPRI_HEARTBEAT_MS", "200")]);
    let png = s.copy("images/photo.png");
    let child = s.cmd(&["convert", "--to", "jpg", &png]).stderr(Stdio::piped()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !tree(s.work.path()).iter().any(|p| p.ends_with(".part")) {
        assert!(Instant::now() < deadline, "job never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let start = Instant::now();
    let st = Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap();
    assert!(st.success());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(130));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cancelling 1 job"));
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    assert_eq!(tree(s.work.path()), ["photo.png"]);
    s.wait_idle();
}

#[test]
fn status_without_helper_and_bad_ids() {
    let s = Session::new(&[]);
    assert_eq!(text(&s.run(&["status"])).0.trim(), "No jobs (helper not running).");
    assert!(!s.dir.path().join("k.sock").exists(), "status never starts a helper");
    let o = s.run(&["cancel", "not-an-id"]);
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn extract_and_compress_through_the_helper() {
    let s = Session::new(&[]);
    let zip = s.copy("archives/sample.zip");
    let o = s.run(&["extract", &zip]);
    assert!(o.status.success(), "{}", text(&o).1);
    assert!(text(&o).0.contains("sample.zip -> sample"));
    let o = s.run(&["compress", "--to", "tar.zst", "sample"]);
    assert!(o.status.success(), "{}", text(&o).1);
    assert!(s.work.path().join("sample.tar.zst").is_file());
    s.wait_idle();
}
