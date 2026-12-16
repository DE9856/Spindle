//! The CLI as a user runs it, through the helper: output, exit codes, enqueue/status/cancel,
//! Ctrl+C. Every test has a private helper (socket + state dir) that exits when idle.

#[path = "../common/mod.rs"]
mod common;

use common::{fixtures, tree};
use std::path::Path;
use std::process::{Command, Output};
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
            ("SPINDLE_SOCKET".to_owned(), dir.path().join("k.sock").to_string_lossy().into_owned()),
            ("SPINDLE_STATE_DIR".to_owned(), dir.path().join("state").to_string_lossy().into_owned()),
            ("SPINDLE_IDLE_MS".to_owned(), "500".to_owned()),
        ];
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Session { dir, work: tempfile::tempdir().unwrap(), env }
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_spindle"));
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
    /// Asks `spindle status` (works on both OSes: a Windows pipe has no file to poll).
    fn wait_idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !text(&self.run(&["status"])).0.contains("helper not running") {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    /// Start the helper now (a job-less `--helper` launch), so timings exclude cold start.
    fn warm(&self) {
        // It exits by itself when idle (SPINDLE_IDLE_MS); reap it then.
        let mut helper = self.cmd(&["--helper"]).spawn().unwrap();
        std::thread::spawn(move || helper.wait());
        let deadline = Instant::now() + Duration::from_secs(5);
        while text(&self.run(&["status"])).0.contains("helper not running") {
            assert!(Instant::now() < deadline, "helper did not start");
            std::thread::sleep(Duration::from_millis(20));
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
    let s = Session::new(&[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    let png = s.copy("images/photo.png");
    // What's checked is not waiting for the job; a cold helper start under a loaded test run
    // can alone take > 1 s on Windows (measured ~200 ms when idle).
    s.warm();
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
    // The helper may already have gone idle and exited (500 ms in tests).
    let st = text(&s.run(&["status"])).0;
    assert!(st.starts_with("No jobs"), "{st}");
    // `cancelled` is reported at once; stopping the worker and deleting its `.part` follow
    // (Windows has no SIGTERM: up to the 3 s grace, then kill).
    let deadline = Instant::now() + Duration::from_secs(5);
    while tree(s.work.path()) != ["photo.png"] && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(tree(s.work.path()), ["photo.png"], "cancelled: no output, no .part");
    s.wait_idle();
}

// Unix only: sends SIGINT with `kill`. Windows Ctrl+C: manual check (`.project-memory/windows.md`).
#[cfg(unix)]
#[test]
fn ctrl_c_cancels_our_jobs_and_exits_130() {
    let s = Session::new(&[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    let png = s.copy("images/photo.png");
    let child =
        s.cmd(&["convert", "--to", "jpg", &png]).stderr(std::process::Stdio::piped()).spawn().unwrap();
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

/// `spindle info` without files: GPU probe in a child process, cached in `<state>/gpu.json`.
/// CI has no GPU, so this checks the report and the cache, not which encoders work.
#[test]
fn info_reports_gpu_encoders_and_caches_them() {
    use spindle_core::gpu::{CANDIDATES, GpuReport};
    let s = Session::new(&[]);
    let probe = |args: &[&str]| -> GpuReport {
        let o = s.run(args);
        assert!(o.status.success(), "{:?}", text(&o));
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        serde_json::from_value(v["gpu"].clone()).unwrap()
    };
    let r = probe(&["--json", "info"]);
    assert!(r.error.is_none(), "probe process failed: {r:?}");
    for e in &r.encoders {
        assert!(CANDIDATES.iter().any(|c| c.0 == e.encoder && c.1 == e.codec && c.2 == e.api), "{e:?}");
        assert!(e.ok || e.detail.is_some(), "a failure says why: {e:?}");
    }
    let cache = s.dir.path().join("state").join("gpu.json");
    let cached: GpuReport = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    assert_eq!(cached, r);
    assert_eq!(probe(&["--json", "info"]), r, "second run reads the cache");
    assert_eq!(probe(&["--json", "info", "--reprobe"]).fingerprint, r.fingerprint);
    assert!(!s.run(&["info", "--reprobe", "x.png"]).status.success(), "--reprobe takes no files");
}

/// `spindle info` lists the worker sandbox layers, checked live. Debug builds can force layers
/// missing (`SPINDLE_SANDBOX_FORCE_MISSING`): info says so, and jobs still run.
#[test]
fn info_reports_sandbox_layers_and_jobs_run_without_them() {
    use spindle_core::sandbox::Layer;
    let layers = |s: &Session| -> Vec<Layer> {
        let o = s.run(&["--json", "info"]);
        assert!(o.status.success(), "{:?}", text(&o));
        let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
        serde_json::from_value(v["sandbox"].clone()).unwrap()
    };
    let s = Session::new(&[]);
    let names: Vec<String> = layers(&s).into_iter().map(|l| l.layer).collect();
    let want: &[&str] = if cfg!(windows) {
        &["job_object", "low_integrity"]
    } else {
        &["cgroups", "no_new_privs", "landlock", "seccomp"]
    };
    assert_eq!(names, want);
    let human = text(&s.run(&["info"])).0;
    assert!(human.contains("Worker sandbox"), "{human}");

    let s = Session::new(&[("SPINDLE_SANDBOX_FORCE_MISSING", "all")]);
    for l in layers(&s) {
        assert!(!l.active, "{l:?}");
    }
    assert!(text(&s.run(&["info"])).0.contains("jobs still run"));
    // The helper this starts sets up no cgroups, its workers no Landlock/seccomp: still fine.
    let name = s.copy("images/photo.png");
    let o = s.run(&["convert", &name, "--to", "webp"]);
    assert!(o.status.success(), "{:?}", text(&o));
    assert_eq!(tree(s.work.path()), ["photo.png", "photo.webp"]);
    s.wait_idle();
}

/// Menus (Explorer keys, GNOME cache) come from `targets --dump`: the built-in document
/// pairs are in it, text types are offered by name only, and `.txt` offers just PDF.
#[test]
fn targets_offer_builtin_documents() {
    let s = Session::new(&[]);
    let o = s.run(&["targets", "--dump"]);
    assert!(o.status.success(), "{}", text(&o).1);
    let dump: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    let conv = |mime: &str| dump["convert"][mime].clone();
    assert_eq!(conv("text/csv"), serde_json::json!(["xlsx"]));
    assert_eq!(conv("text/markdown"), serde_json::json!(["html", "pdf"]));
    assert_eq!(conv("text/plain"), serde_json::json!(["pdf"]));
    for m in [
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "application/vnd.ms-excel",
        "application/vnd.oasis.opendocument.spreadsheet",
    ] {
        assert_eq!(conv(m), serde_json::json!(["csv"]), "{m}");
    }
    assert_eq!(dump["by_name"]["text/plain"], serde_json::json!(["txt", "text"]));
    assert_eq!(dump["by_name"]["text/markdown"], serde_json::json!(["md", "markdown"]));
    assert_eq!(dump["aliases"]["text/x-csv"], "text/csv");
    assert_eq!(dump["aliases"]["application/x-msexcel"], "application/vnd.ms-excel");
    // A file is judged by content + name, like the worker does.
    let csv = s.copy("docs/ids.csv");
    assert_eq!(text(&s.run(&["targets", &csv])).0.trim(), "xlsx");
    let o = s.run(&["targets", "--mime", "text/plain"]);
    assert_eq!(text(&o).0.trim(), "pdf");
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

#[test]
fn enqueue_notifies_when_done_convert_does_not() {
    let s = Session::new(&[]);
    let png = s.copy("images/photo.png");
    let log = s.dir.path().join("state/notifications.jsonl");
    assert!(s.run(&["convert", "--to", "jpg", &png]).status.success());
    assert!(!log.exists(), "CLI convert is silent");
    assert!(s.run(&["enqueue", "--to", "webp", &png]).status.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    while !log.exists() {
        assert!(Instant::now() < deadline, "no notification");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(50)); // the line is written in one call
    let n = std::fs::read_to_string(&log).unwrap();
    assert_eq!(n.lines().count(), 1, "{n}");
    assert!(n.contains(r#""summary":"Converted photo.webp""#), "{n}");
    s.wait_idle();
}

#[test]
fn convert_contents_of_folders() {
    let s = Session::new(&[]);
    let w = s.work.path();
    std::fs::create_dir_all(w.join("Pics/deep")).unwrap();
    for (from, to) in [
        ("images/photo.png", "Pics/a.png"),
        ("images/photo.png", "Pics/deep/b.png"),
        ("images/photo.png", "Pics/.hidden.png"),
        ("audio/tone.mp3", "Pics/song.mp3"),
    ] {
        std::fs::copy(fixtures().join(from), w.join(to)).unwrap();
    }
    std::fs::write(w.join("Pics/fake.png"), b"not a png").unwrap();
    let o = s.run(&["convert", "--to", "webp", "--contents", "image", "--recursive", "Pics"]);
    let (out, err) = text(&o);
    let out = out.replace('\\', "/"); // labels use the OS separator
    assert_eq!(o.status.code(), Some(1), "fake.png fails: {out} {err}");
    assert!(out.contains("Pics/a.png -> Pics (WEBP)/a.webp"), "labels name each file: {out}");
    assert!(out.contains("Pics/deep/b.png -> Pics (WEBP)/deep/b.webp"), "{out}");
    assert!(err.contains("fake.png"), "{err}");
    assert_eq!(tree(&w.join("Pics (WEBP)")), ["a.webp", "deep/", "deep/b.webp"]);

    // Nothing to do: refused before anything is created.
    let o = s.run(&["convert", "--to", "mp3", "--contents", "audio", "Pics (WEBP)"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o).1.contains("no audio files to convert to MP3 in Pics (WEBP)"), "{}", text(&o).1);
    assert!(!w.join("Pics (WEBP) (MP3)").exists());
    // From the menu the refusal is a notification.
    let o = s.run(&["enqueue", "--to", "mp3", "--contents", "audio", "Pics (WEBP)"]);
    assert!(!o.status.success());
    let log = std::fs::read_to_string(s.dir.path().join("state/notifications.jsonl")).unwrap();
    assert!(log.contains("No audio files to convert"), "{log}");
    s.wait_idle();
}

#[test]
fn settings_file_and_downloads_fallback() {
    let s = Session::new(&[]);
    let w = s.work.path();
    let state = s.dir.path().join("state");
    // Malformed: reported, defaults used.
    std::fs::create_dir_all(state.join("config")).unwrap();
    std::fs::write(state.join("config/settings.json"), "{oops").unwrap();
    let o = s.run(&["settings"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o).1.contains("settings file ignored"), "{}", text(&o).1);
    // Recursive by setting (the helper reads it when it starts).
    std::fs::write(state.join("config/settings.json"), r#"{"recursive_folders": true}"#).unwrap();
    let o = s.run(&["settings"]);
    assert!(o.status.success() && text(&o).0.contains(r#""recursive_folders": true"#), "{}", text(&o).0);
    std::fs::create_dir_all(w.join("P/sub")).unwrap();
    std::fs::copy(fixtures().join("images/photo.png"), w.join("P/sub/a.png")).unwrap();
    assert!(s.run(&["convert", "--to", "jpg", "--contents", "image", "P"]).status.success());
    assert!(w.join("P (JPG)/sub/a.jpg").exists());

    // A read-only source folder: outputs go to Downloads/Spindle, and the notice says so.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let ro = w.join("ro");
        std::fs::create_dir(&ro).unwrap();
        std::fs::copy(fixtures().join("images/photo.png"), ro.join("photo.png")).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(ro.join("probe"), b"").is_ok() {
            eprintln!("skipped fallback part: running as root");
        } else {
            let o = s.run(&["convert", "--to", "webp", "ro/photo.png"]);
            assert!(o.status.success(), "{}", text(&o).1);
            assert!(state.join("Downloads/Spindle/photo.webp").exists(), "{}", text(&o).0);
            assert!(s.run(&["enqueue", "--to", "bmp", "ro/photo.png"]).status.success());
            let log = state.join("notifications.jsonl");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !std::fs::read_to_string(&log).is_ok_and(|n| n.ends_with('\n')) {
                assert!(Instant::now() < deadline, "no notification");
                std::thread::sleep(Duration::from_millis(20));
            }
            let n = std::fs::read_to_string(&log).unwrap();
            assert!(
                n.contains("Saved photo.bmp in Downloads/Spindle (the original folder is read-only)"),
                "{n}"
            );
        }
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    s.wait_idle();
}
