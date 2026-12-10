//! `spindle --worker` end to end, driven like the helper will: one job JSON on stdin,
//! NDJSON events on stdout, exit code. No CLI involved.

#[path = "../common/mod.rs"]
mod common;

use common::{fixtures, tree};
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Run {
    events: Vec<Value>,
    code: Option<i32>,
    stderr: String,
}

impl Run {
    fn of(&self, kind: &str) -> Vec<&Value> {
        self.events.iter().filter(|e| e["type"] == kind).collect()
    }
    fn last(&self) -> &Value {
        self.events.last().expect("some event")
    }
}

// A valid ULID (Crockford base32 has no I, L, O, U).
const ID: &str = "01KGT3ST7WRKR0000000000ABC";

fn worker(job: Value, env: &[(&str, &str)]) -> Run {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spindle"))
        .arg("--worker")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(format!("{job}\n").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let events = stdout
        .lines()
        .map(|l| {
            serde_json::from_str(l).unwrap_or_else(|e| panic!("stdout must be protocol only: {l:?}: {e}"))
        })
        .collect();
    Run { events, code: out.status.code(), stderr: String::from_utf8_lossy(&out.stderr).into_owned() }
}

fn job(op: &str, inputs: &[&Path], target: Option<&str>, options: Value) -> Value {
    let mut j = json!({ "job_id": ID, "op": op, "inputs": inputs, "options": options });
    if let Some(t) = target {
        j["target"] = json!(t);
    }
    j
}

/// What the helper does before spawning a worker: create the empty `.part` (a file, or a
/// staging folder for extraction) and name it in `options.output`.
fn with_output(mut j: Value, part: &Path, dir: bool) -> Value {
    if dir {
        std::fs::create_dir(part).unwrap();
    } else {
        std::fs::write(part, b"").unwrap();
    }
    j["options"]["output"] = json!(part);
    j
}

fn copy(name: &str, into: &Path) -> std::path::PathBuf {
    let dst = into.join(Path::new(name).file_name().unwrap());
    std::fs::copy(fixtures().join(name), &dst).unwrap();
    dst
}

#[test]
fn convert_reports_progress_and_done() {
    let tmp = tempfile::tempdir().unwrap();
    let src = copy("images/photo.png", tmp.path());
    let part = tmp.path().join("photo.jpg.part");
    let r = worker(with_output(job("convert", &[&src], Some("jpg"), json!({})), &part, false), &[]);
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    assert_eq!(r.events[0]["type"], "progress", "first event is progress");
    assert!(r.events.iter().all(|e| e["job_id"] == ID));
    let done = r.last();
    assert_eq!(done["type"], "done");
    assert_eq!(Path::new(done["output"].as_str().unwrap()), part, "reports the .part; the helper renames it");
    assert!(std::fs::metadata(&part).unwrap().len() > 0);
    assert_eq!(tree(tmp.path()), ["photo.jpg.part", "photo.png"], "nothing else written");
}

#[test]
fn no_reserved_output_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let src = copy("images/photo.png", tmp.path());
    let r = worker(job("convert", &[&src], Some("jpg"), json!({})), &[]);
    assert_eq!((r.code, r.last()["code"].as_str()), (Some(1), Some("path_error")));
    // A named but missing `.part` is not created either.
    let mut j = job("convert", &[&src], Some("jpg"), json!({}));
    j["options"]["output"] = json!(tmp.path().join("photo.jpg.part"));
    let r = worker(j, &[]);
    assert_eq!((r.code, r.last()["code"].as_str()), (Some(1), Some("io_error")));
    assert_eq!(tree(tmp.path()), ["photo.png"]);
}

/// GPU encoder failures fall back to the CPU (CLAUDE.md Failure handling). Forced with
/// `SPINDLE_TEST_GPU_FAIL`, so it runs without a GPU: `open` -> CPU at once; `encode` (fails at
/// frame 4) -> the job runs again on the CPU into the same, emptied `.part`. Both report
/// `gpu_failed` so the helper stops using the encoder.
#[test]
fn gpu_failure_falls_back_to_cpu() {
    for mode in ["open", "encode"] {
        let tmp = tempfile::tempdir().unwrap();
        let src = copy("video/clip.webm", tmp.path());
        // MOV can't hold the WebM's VP9: the video is encoded.
        let j = job("convert", &[&src], Some("mov"), json!({ "gpu_encoder": "h264_nvenc" }));
        let j = with_output(j, &tmp.path().join("clip.mov.part"), false);
        let r = worker(j, &[("SPINDLE_TEST_GPU_FAIL", mode)]);
        assert_eq!(r.code, Some(0), "{mode}: {}", r.stderr);
        let done = r.last();
        assert_eq!(done["gpu_failed"], "h264_nvenc", "{mode}: {done}");
        let method = done["method"].as_str().unwrap();
        assert!(method.contains("libopenh264") && method.contains("forced"), "{mode}: {method}");
        assert_eq!(tree(tmp.path()), ["clip.mov.part", "clip.webm"], "{mode}");
    }
    // Without a failure the field is absent.
    let tmp = tempfile::tempdir().unwrap();
    let src = copy("video/clip.webm", tmp.path());
    let j = job("convert", &[&src], Some("mov"), json!({ "gpu_encoder": "none" }));
    let r = worker(with_output(j, &tmp.path().join("clip.mov.part"), false), &[]);
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    assert!(r.last().get("gpu_failed").is_none(), "{}", r.last());
}

#[test]
fn extract_and_compress() {
    let tmp = tempfile::tempdir().unwrap();
    let zip = copy("archives/sample.zip", tmp.path());
    let staging = tmp.path().join("sample.part");
    let r =
        worker(with_output(job("extract", &[&zip], None, json!({ "mode": "folder" })), &staging, true), &[]);
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    // Folder mode: the staging folder itself is the output (the helper renames it).
    assert_eq!(Path::new(r.last()["output"].as_str().unwrap()), staging);
    assert!(staging.join("sample/numbers.csv").is_file());

    // Smart mode with a single top folder: that folder is reported, to be placed directly.
    let smart = tmp.path().join("smart.part");
    let r = worker(with_output(job("extract", &[&zip], None, json!({})), &smart, true), &[]);
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    assert_eq!(Path::new(r.last()["output"].as_str().unwrap()), smart.join("sample"));

    let part = tmp.path().join("sample.tar.zst.part");
    let r = worker(with_output(job("compress", &[&staging], Some("tar.zst"), json!({})), &part, false), &[]);
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    assert_eq!(Path::new(r.last()["output"].as_str().unwrap()), part);
    assert!(std::fs::metadata(&part).unwrap().len() > 0);
}

#[test]
fn clean_failures_exit_1_with_a_code() {
    let tmp = tempfile::tempdir().unwrap();
    let src = copy("images/photo.png", tmp.path());
    let part = tmp.path().join("out.part");
    let r = worker(with_output(job("convert", &[&src], Some("mp4"), json!({})), &part, false), &[]);
    assert_eq!(r.code, Some(1));
    assert_eq!(
        (r.last()["type"].as_str(), r.last()["code"].as_str()),
        (Some("failed"), Some("unsupported_format"))
    );

    let bad = copy("malicious/truncated.png", tmp.path());
    let mut j = job("convert", &[&bad], Some("jpg"), json!({}));
    j["options"]["output"] = json!(part);
    let r = worker(j, &[]);
    assert_eq!(r.code, Some(1));
    assert_eq!(r.last()["code"], "corrupt_file");
    // The worker deletes nothing; the helper removes the `.part` of a failed job.
    assert_eq!(tree(tmp.path()), ["out.part", "photo.png", "truncated.png"]);

    let r = worker(job("convert", &[&src, &src], Some("jpg"), json!({})), &[]);
    assert_eq!(r.last()["code"], "path_error", "convert takes exactly one input");
    let r = worker(job("tool", &[&src], None, json!({})), &[]);
    assert_eq!(r.last()["code"], "unsupported_format");
}

#[test]
fn encrypted_zip_password_comes_through_stdin() {
    let tmp = tempfile::tempdir().unwrap();
    let zip = copy("archives/sample.zip", tmp.path());
    // Not encrypted: a password is simply unused. (Encrypted fixture: see PLAN gaps.)
    let j = job("extract", &[&zip], None, json!({ "password": "secret" }));
    let r = worker(with_output(j, &tmp.path().join("sample.part"), true), &[]);
    assert_eq!(r.code, Some(0), "{}", r.stderr);
}

#[test]
fn bad_input_line_exits_2() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_spindle"))
        .arg("--worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"{not json\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["type"], "error");
}

#[test]
fn heartbeat_while_busy() {
    let tmp = tempfile::tempdir().unwrap();
    let src = copy("images/photo.png", tmp.path());
    let r = worker(
        with_output(
            job("convert", &[&src], Some("jpg"), json!({})),
            &tmp.path().join("photo.jpg.part"),
            false,
        ),
        &[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")],
    );
    assert_eq!(r.code, Some(0));
    assert!(r.of("progress").len() >= 6, "heartbeats during the 2 s pause: {}", r.of("progress").len());
}

#[test]
fn broken_workers_are_distinguishable() {
    let tmp = tempfile::tempdir().unwrap();
    let src = copy("images/photo.png", tmp.path());
    let j = job("convert", &[&src], Some("jpg"), json!({}));
    let r = worker(j.clone(), &[("SPINDLE_WORKER_TEST", "panic")]);
    assert_eq!(r.code, Some(101), "Rust panic exit code");
    assert!(r.events.is_empty() && r.stderr.contains("SPINDLE_WORKER_TEST=panic"));
    let r = worker(j.clone(), &[("SPINDLE_WORKER_TEST", "exit3")]);
    assert_eq!(r.code, Some(3));
    let r = worker(j.clone(), &[("SPINDLE_WORKER_TEST", "abort")]);
    // Unix: killed by SIGABRT (no code). Windows: abort() is a fail-fast exit, 0xC0000409.
    let aborted = if cfg!(windows) { Some(0xC000_0409_u32 as i32) } else { None };
    assert_eq!(r.code, aborted, "abort");

    // Hang: silent forever; the helper will kill it after 60 s. Here: kill after 1 s.
    let mut child = Command::new(env!("CARGO_BIN_EXE_spindle"))
        .arg("--worker")
        .env("SPINDLE_WORKER_TEST", "hang")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(format!("{j}\n").as_bytes()).unwrap();
    let start = Instant::now();
    std::thread::sleep(Duration::from_secs(1));
    assert!(child.try_wait().unwrap().is_none(), "still running");
    child.kill().unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.stdout.is_empty(), "no heartbeat from a hung worker");
    assert!(start.elapsed() < Duration::from_secs(5));
}
