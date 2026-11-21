//! Phase 2 performance targets (`CLAUDE.md`): queued < 50 ms warm / < 300 ms cold, first
//! progress < 1 s, idle helper memory. Ignored by default; run against a release build:
//! `cargo test --release -p khepri --test perf -- --ignored --nocapture`.
//! Debug builds only print the numbers (they are several times slower).

#[path = "../common/mod.rs"]
mod common;

use common::fixtures;
use std::io::BufRead;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_khepri");

fn cmd(dir: &Path) -> Command {
    let mut c = Command::new(BIN);
    c.env("KHEPRI_SOCKET", dir.join("k.sock"))
        .env("KHEPRI_STATE_DIR", dir.join("state"))
        .env("KHEPRI_CONFIG_DIR", dir.join("config"))
        .env("KHEPRI_DOWNLOADS_DIR", dir.join("dl"))
        .env("KHEPRI_IDLE_MS", "1500")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

fn timed(c: &mut Command) -> Duration {
    let t = Instant::now();
    assert!(c.status().unwrap().success());
    t.elapsed()
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// (pid, RSS kB, PSS kB) of the helper serving `dir`'s socket.
#[cfg(target_os = "linux")]
fn helper_memory(dir: &Path) -> Option<(u32, u64, u64)> {
    let sock = dir.join("k.sock");
    for e in std::fs::read_dir("/proc").ok()?.filter_map(Result::ok) {
        let Ok(cmdline) = std::fs::read(e.path().join("cmdline")) else { continue };
        let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        if args.get(1) == Some(&&b"--helper"[..]) && args.get(3) == Some(&sock.as_os_str().as_encoded_bytes())
        {
            let roll = std::fs::read_to_string(e.path().join("smaps_rollup")).ok()?;
            let field = |name: &str| {
                roll.lines().find(|l| l.starts_with(name))?.split_whitespace().nth(1)?.parse::<u64>().ok()
            };
            let pid = e.file_name().to_str()?.parse().ok()?;
            return Some((pid, field("Rss:")?, field("Pss:")?));
        }
    }
    None
}

#[test]
#[ignore = "perf: run in release with --ignored"]
fn phase2_targets() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let png = d.join("photo.png");
    std::fs::copy(fixtures().join("images/photo.png"), &png).unwrap();
    let release = !cfg!(debug_assertions);

    let cold = timed(cmd(d).args(["enqueue", "--to", "jpg"]).arg(&png));
    std::thread::sleep(Duration::from_millis(300));
    let warm = median((0..9).map(|_| timed(cmd(d).args(["enqueue", "--to", "bmp"]).arg(&png))).collect());

    // First progress event of a CLI convert, from process start.
    let t = Instant::now();
    let mut child =
        cmd(d).args(["--json", "convert", "--to", "webp"]).arg(&png).stdout(Stdio::piped()).spawn().unwrap();
    let mut first = None;
    let mut finished = None;
    for line in std::io::BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        if first.is_none() && line.contains(r#""type":"progress""#) {
            first = Some(t.elapsed());
        }
        if line.contains(r#""type":"done""#) {
            finished = Some(t.elapsed());
        }
    }
    assert!(child.wait().unwrap().success());
    let (first, finished) = (first.expect("progress event"), finished.expect("done"));

    println!("cold enqueue (process, helper start) {:7.1} ms   target < 300", ms(cold));
    println!("warm enqueue (whole process, median) {:7.1} ms   target < 50", ms(warm));
    println!("first progress (CLI convert)         {:7.1} ms   target < 1000", ms(first));
    println!("photo.png -> webp done               {:7.1} ms", ms(finished));
    #[cfg(target_os = "linux")]
    {
        std::thread::sleep(Duration::from_millis(200));
        if let Some((pid, rss, pss)) = helper_memory(d) {
            println!(
                "idle helper after jobs   RSS {:5.1} MB, PSS {:5.1} MB   target < 30 (PSS)",
                rss as f64 / 1024.0,
                pss as f64 / 1024.0
            );
            // Release builds ignore KHEPRI_IDLE_MS (5 min idle): stop it here.
            let _ = Command::new("kill").arg(pid.to_string()).status();
            if release {
                assert!(pss < 30 * 1024, "idle helper PSS {pss} kB");
            }
        }
    }
    if release {
        assert!(cold < Duration::from_millis(300), "cold {cold:?}");
        assert!(warm < Duration::from_millis(50), "warm {warm:?}");
        assert!(first < Duration::from_secs(1), "first progress {first:?}");
    }
    // Let the helper exit before the temp dir goes.
    let deadline = Instant::now() + Duration::from_secs(5);
    while d.join("k.sock").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}
