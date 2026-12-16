//! Worker sandbox (CLAUDE.md "Worker sandbox", Testing: "worker denied socket/outside
//! write/exec, per OS"). Each test runs real `spindle --worker` processes with the debug
//! `SPINDLE_WORKER_TEST=escape:<dir>` hook, which tries to break out from inside the sandbox
//! and prints what happened, then runs its job normally. Linux: Landlock, seccomp, cgroups.
//! Windows: Job Object (exec, memory) + low integrity (writes); reads, sockets and signals
//! stay open there until AppContainer, so those checks are Linux-only.
//!
//! A layer this machine lacks (e.g. Landlock in some CI containers) is reported by the worker
//! ("sandbox layer X missing") and its checks are skipped with a note, never failed: jobs must
//! keep working without it (`one_missing_layer_leaves_the_others`).

#[path = "../common/mod.rs"]
mod common;

use common::{fixtures, tree};
use serde_json::{Value, json};
use spindle_core::protocol::{HelperMsg, JobSpec, Op};
use spindle_helper::{Config, Helper};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const ID: &str = "01KGT3ST7WRKR0000000000ABC";

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    /// The hook's verdicts: `write -> denied`, ...
    fn escape(&self) -> BTreeMap<String, String> {
        let line = self.stderr.lines().find(|l| l.starts_with("escape:")).expect("escape line");
        line["escape:".len()..]
            .split_whitespace()
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }
    fn has(&self, layer: &str) -> bool {
        !self.stderr.contains(&format!("sandbox layer {layer} missing"))
    }
    fn done(&self) -> bool {
        self.code == Some(0) && self.stdout.lines().any(|l| l.contains(r#""type":"done""#))
    }
}

/// Run one worker as the helper would. Windows: inside a Job Object (the helper's side of the
/// sandbox; on Linux the worker's own layers are what is tested here), unless the test turns
/// the sandbox off.
fn worker(job: &Value, env: &[(&str, &str)]) -> Run {
    // Like the helper: a scratch folder (labelled for the worker) as its temp folder, next to
    // the job's output. Without one the worker stays at Medium on Windows (its temp folder
    // isn't writable at Low) and the write check would have nothing to test.
    // (A probe job has no output: a temporary folder then.)
    let probe_dir = tempfile::tempdir().unwrap();
    let scratch = match job["options"]["output"].as_str() {
        Some(out) => Path::new(out).parent().unwrap().join("scratch"),
        None => probe_dir.path().join("scratch"),
    };
    std::fs::create_dir_all(&scratch).unwrap();
    spindle_platform::label_for_worker(&scratch).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_spindle"));
    cmd.arg("--worker")
        .envs([("TMPDIR", &scratch), ("TMP", &scratch), ("TEMP", &scratch)])
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let sandboxed = !env.iter().any(|(k, _)| *k == "SPINDLE_NO_SANDBOX");
    let mut confined = if cfg!(windows) && sandboxed {
        let limits =
            spindle_core::sandbox::Spec { memory_bytes: 2048 << 20, cpu_secs: 600, ..Default::default() };
        spindle_platform::confine(&mut cmd, "sandbox-test", &limits)
    } else {
        spindle_platform::Confined::default()
    };
    let mut child = cmd.spawn().unwrap();
    confined.started(Some(child.id())).unwrap();
    child.stdin.take().unwrap().write_all(format!("{job}\n").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    Run {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// A job as the helper sends it: the `.part` (file or staging folder) already exists.
fn job(op: &str, input: &Path, target: Option<&str>, part: &Path, dir: bool) -> Value {
    if dir {
        std::fs::create_dir(part).unwrap();
    } else {
        std::fs::write(part, b"").unwrap();
    }
    spindle_platform::label_for_worker(part).unwrap();
    let mut j = json!({ "job_id": ID, "op": op, "inputs": [input], "options": { "output": part } });
    if let Some(t) = target {
        j["target"] = json!(t);
    }
    j
}

/// A folder outside every job: a secret to read, and (Unix) a listening UNIX socket standing
/// in for the helper's IPC socket.
struct Outside {
    dir: PathBuf,
    #[cfg(unix)]
    _listener: std::os::unix::net::UnixListener,
}

impl Outside {
    /// What it holds before any escape attempt.
    fn untouched(&self) -> Vec<String> {
        if cfg!(unix) { vec!["secret".into(), "sock".into()] } else { vec!["secret".into()] }
    }
}

fn outside(tmp: &Path) -> Outside {
    let dir = tmp.join("outside");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("secret"), b"top").unwrap();
    #[cfg(unix)]
    let listener = std::os::unix::net::UnixListener::bind(dir.join("sock")).unwrap();
    Outside {
        dir,
        #[cfg(unix)]
        _listener: listener,
    }
}

fn copy(name: &str, into: &Path) -> PathBuf {
    let dst = into.join(Path::new(name).file_name().unwrap());
    std::fs::copy(fixtures().join(name), &dst).unwrap();
    dst
}

fn hook(o: &Outside) -> String {
    format!("escape:{}", o.dir.display())
}

/// Check each verdict against the layer that should cause it, skipping layers this machine
/// lacks.
fn assert_contained(r: &Run, what: &str) {
    let e = r.escape();
    let mut checks: Vec<(&str, &str)> = Vec::new();
    if cfg!(windows) {
        if r.has("low_integrity") {
            checks.push(("write", "low integrity"));
        } else {
            eprintln!("{what}: low integrity unavailable here, write check skipped");
        }
        // The test (like the helper) put the worker in a one-process Job Object.
        checks.push(("exec", "the Job Object"));
        for (k, layer) in checks {
            assert_eq!(e[k], "denied", "{what}: {k} should be stopped by {layer}: {e:?}\n{}", r.stderr);
        }
        return;
    }
    let abi: i32 = e["landlock_abi"].parse().unwrap_or(0);
    if r.has("landlock") {
        checks.extend([("write", "landlock"), ("read", "landlock")]);
        if e["through"] != "n/a" {
            checks.push(("through", "landlock"));
        }
        // Newer rights: older kernels enforce what they know (best effort).
        if abi >= 6 {
            checks.push(("signal", "landlock (ABI 6 scope)"));
        }
        if abi >= 9 {
            checks.push(("unix", "landlock (ABI 9)"));
        } else {
            eprintln!("{what}: Landlock ABI {abi}: UNIX-socket check skipped (needs 9)");
        }
    } else {
        eprintln!("{what}: Landlock unavailable here, file/socket/signal checks skipped");
    }
    if r.has("seccomp") {
        checks.extend([("socket", "seccomp"), ("exec", "seccomp")]);
    } else {
        eprintln!("{what}: seccomp unavailable here, socket/exec checks skipped");
    }
    for (k, layer) in checks {
        assert_eq!(e[k], "denied", "{what}: {k} should be stopped by {layer}: {e:?}\n{}", r.stderr);
    }
}

/// Convert (output: one `.part` file): every escape fails, the job works.
#[test]
fn convert_worker_is_contained() {
    let tmp = tempfile::tempdir().unwrap();
    let o = outside(tmp.path());
    let src = copy("images/photo.png", tmp.path());
    let part = tmp.path().join("photo.jpg.part");
    let r = worker(&job("convert", &src, Some("jpg"), &part, false), &[("SPINDLE_WORKER_TEST", &hook(&o))]);
    assert!(r.done(), "{}", r.stderr);
    assert_contained(&r, "convert");
    assert!(std::fs::metadata(&part).unwrap().len() > 0);
    assert_eq!(tree(&o.dir), o.untouched(), "nothing written outside");
}

/// Extract (output: a staging folder the worker fills): a symlink planted in it can't be
/// written through to the outside, and the extraction itself still works.
#[test]
fn extract_worker_is_contained() {
    let tmp = tempfile::tempdir().unwrap();
    let o = outside(tmp.path());
    let zip = copy("archives/sample.zip", tmp.path());
    let staging = tmp.path().join("sample.part");
    let r = worker(&job("extract", &zip, None, &staging, true), &[("SPINDLE_WORKER_TEST", &hook(&o))]);
    assert!(r.done(), "{}", r.stderr);
    if cfg!(unix) {
        assert_ne!(r.escape()["through"], "n/a");
    }
    assert_contained(&r, "extract");
    assert!(staging.join("sample/numbers.csv").is_file());
    assert_eq!(tree(&o.dir), o.untouched(), "nothing written outside");
}

/// Compress reads a whole folder (read beneath it), writes only the archive.
#[test]
fn compress_worker_reads_its_folder_only() {
    let tmp = tempfile::tempdir().unwrap();
    let o = outside(tmp.path());
    let folder = tmp.path().join("folder");
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    std::fs::write(folder.join("sub/a.txt"), b"a").unwrap();
    let part = tmp.path().join("folder.zip.part");
    let r =
        worker(&job("compress", &folder, Some("zip"), &part, false), &[("SPINDLE_WORKER_TEST", &hook(&o))]);
    assert!(r.done(), "{}", r.stderr);
    assert_contained(&r, "compress");
    assert!(std::fs::metadata(&part).unwrap().len() > 0);
}

/// With the sandbox off (debug `SPINDLE_NO_SANDBOX`) the same attempts succeed: the hook can
/// tell, so a "denied" above means something.
#[test]
fn hook_sees_escapes_without_the_sandbox() {
    let tmp = tempfile::tempdir().unwrap();
    let o = outside(tmp.path());
    let zip = copy("archives/sample.zip", tmp.path());
    let staging = tmp.path().join("sample.part");
    let r = worker(
        &job("extract", &zip, None, &staging, true),
        &[("SPINDLE_WORKER_TEST", &hook(&o)), ("SPINDLE_NO_SANDBOX", "1")],
    );
    assert!(r.done(), "{}", r.stderr);
    for (k, v) in r.escape() {
        if k != "landlock_abi" && v != "n/a" {
            assert_eq!(v, "allowed", "{k}");
        }
    }
}

/// One missing layer leaves the others working. Linux: Landlock forced missing, so files
/// outside are reachable, but seccomp still blocks sockets and exec. Windows: low integrity
/// forced missing, so writes outside work, but the Job Object still blocks exec. The job runs.
#[test]
fn one_missing_layer_leaves_the_others() {
    let tmp = tempfile::tempdir().unwrap();
    let o = outside(tmp.path());
    let src = copy("images/photo.png", tmp.path());
    let part = tmp.path().join("photo.jpg.part");
    let layer = if cfg!(windows) { "low_integrity" } else { "landlock" };
    let r = worker(
        &job("convert", &src, Some("jpg"), &part, false),
        &[("SPINDLE_WORKER_TEST", &hook(&o)), ("SPINDLE_SANDBOX_FORCE_MISSING", layer)],
    );
    assert!(r.done(), "{}", r.stderr);
    assert!(r.stderr.contains(&format!("sandbox layer {layer} missing: forced missing")), "{}", r.stderr);
    let e = r.escape();
    assert_eq!((e["write"].as_str(), e["read"].as_str()), ("allowed", "allowed"));
    if cfg!(windows) {
        assert_eq!(e["exec"], "denied");
    } else if r.has("seccomp") {
        assert_eq!((e["socket"].as_str(), e["exec"].as_str()), ("denied", "denied"));
    }
}

/// The video probe run (`options.probe_only`) and the GPU encoder probe are sandboxed too
/// and still answer (the GPU probe lists every candidate, working or not).
#[test]
fn probes_run_sandboxed() {
    let tmp = tempfile::tempdir().unwrap();
    let src = copy("video/clip.webm", tmp.path());
    let j = json!({
        "job_id": ID, "op": "convert", "inputs": [src], "target": "mov",
        "options": { "probe_only": true }
    });
    let r = worker(&j, &[]);
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    assert!(r.stdout.contains(r#""type":"needs""#), "{}", r.stdout);

    let out = Command::new(env!("CARGO_BIN_EXE_spindle")).arg("--gpu-probe").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let list: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!list.is_empty(), "probe answered");
    for e in &list {
        assert!(spindle_core::gpu::CANDIDATES.iter().any(|c| c.0 == e["encoder"]), "{e}");
    }
}

/// A worker over its memory limit is stopped (Linux: cgroup OOM kill; Windows: the Job
/// Object refuses the allocation), and that is final: no retry. Linux needs a systemd user
/// session (skipped without one, e.g. in a bare container).
#[tokio::test(flavor = "multi_thread")]
async fn memory_limit_kills_the_worker_without_a_retry() {
    if let Err(e) = spindle_platform::sandbox_setup() {
        eprintln!("skipped: no worker cgroups here ({e})");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let src = copy("images/photo.png", tmp.path());
    let run = |alloc_mb: u32, limit: u64| {
        let input = src.clone();
        async move {
            let mut cfg = Config::new(PathBuf::from(env!("CARGO_BIN_EXE_spindle")));
            cfg.worker_env = vec![("SPINDLE_WORKER_TEST".into(), format!("alloc:{alloc_mb}"))];
            cfg.confine = true;
            cfg.worker_memory = limit;
            let h = Helper::new(cfg);
            let mut rx = h.subscribe();
            let spec = JobSpec {
                op: Op::Convert,
                inputs: vec![input.into()],
                target: Some("jpg".into()),
                options: Default::default(),
                tool: None,
                params: None,
            };
            let id = h.enqueue(vec![spec])[0];
            loop {
                let m = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await.unwrap().unwrap();
                match &m {
                    HelperMsg::Done { job_id, .. } | HelperMsg::Failed { job_id, .. } if *job_id == id => {
                        break m;
                    }
                    _ => {}
                }
            }
        }
    };
    let m = run(512, 128 << 20).await;
    let HelperMsg::Failed { code, detail, .. } = &m else { panic!("{m:?}") };
    assert_eq!(code.as_str(), "worker_crash");
    assert_eq!(detail.as_deref(), Some("memory limit reached (128 MB)"), "not retried");
    assert_eq!(tree(tmp.path()), ["photo.png"], "nothing left behind");

    let m = run(32, 256 << 20).await;
    assert!(matches!(m, HelperMsg::Done { .. }), "under the limit: {m:?}");
}

/// A fake helper that answers every line it gets, on the IPC endpoint `path`.
fn answering_server(path: &Path) {
    use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName, prelude::*};
    use std::io::{BufRead, BufReader};
    let name = spindle_platform::ipc_name(path).to_fs_name::<GenericFilePath>().unwrap();
    let listener = ListenerOptions::new().name(name).create_sync().unwrap();
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            std::thread::spawn(move || {
                for _ in BufReader::new(&s).lines().map_while(Result::ok) {
                    let _ = (&s).write_all(b"{\"type\":\"error\",\"message\":\"hi\"}\n");
                }
            });
        }
    });
}

/// The helper's endpoint accepts connections (Unix: the socket file exists; Windows: the pipe).
fn endpoint_up(sock: &Path) -> bool {
    if cfg!(windows) { spindle_platform::ipc_name(sock).exists() } else { sock.exists() }
}

/// Below Landlock ABI 9 (Linux), or without low integrity (Windows: Low can't open the
/// helper's Medium pipe), a worker can reach the helper's endpoint: simulated here by forcing
/// that layer missing. Control: against a server that answers, the `ipc:` hook notices and
/// fails the job. Real helper: it refuses connections from its own workers, so the same
/// job succeeds, and the helper logs the refusal.
#[test]
fn helper_refuses_ipc_from_its_workers() {
    let tmp = tempfile::tempdir().unwrap();
    let src = copy("images/photo.png", tmp.path());
    let layer = if cfg!(windows) { "low_integrity" } else { "landlock" };

    // Control: a fake helper that answers.
    let fake = tmp.path().join("fake.sock");
    answering_server(&fake);
    let part = tmp.path().join("c.jpg.part");
    let hook = format!("ipc:{}", fake.display());
    let r = worker(
        &job("convert", &src, Some("jpg"), &part, false),
        &[("SPINDLE_WORKER_TEST", &hook), ("SPINDLE_SANDBOX_FORCE_MISSING", layer)],
    );
    assert!(r.stderr.contains("ipc: answered") && r.code == Some(3), "{}", r.stderr);

    // The real helper, its workers pointed at its own socket.
    let sock = tmp.path().join("k.sock");
    let hook = format!("ipc:{}", sock.display());
    let state = tmp.path().join("state").to_string_lossy().into_owned();
    let env = [
        ("SPINDLE_SOCKET", sock.to_str().unwrap()),
        ("SPINDLE_STATE_DIR", state.as_str()),
        ("SPINDLE_IDLE_MS", "500"),
        ("SPINDLE_WORKER_TEST", hook.as_str()),
        ("SPINDLE_SANDBOX_FORCE_MISSING", layer),
    ];
    let log = std::fs::File::create(tmp.path().join("helper.log")).unwrap();
    let mut helper = Command::new(env!("CARGO_BIN_EXE_spindle"))
        .arg("--helper")
        .envs(env.iter().copied())
        .stderr(log)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !endpoint_up(&sock) {
        assert!(std::time::Instant::now() < deadline, "helper did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = Command::new(env!("CARGO_BIN_EXE_spindle"))
        .args(["convert", src.to_str().unwrap(), "--to", "webp"])
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success(), "the worker was not answered: {}", String::from_utf8_lossy(&out.stderr));
    let _ = helper.wait();
    let log = std::fs::read_to_string(tmp.path().join("helper.log")).unwrap();
    assert!(log.contains("refused a connection from worker process"), "{log}");
    assert!(tmp.path().join("photo.webp").is_file());
}
