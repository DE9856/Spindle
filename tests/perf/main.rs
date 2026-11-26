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

// ------------------------------------------------------------------------------------------
// Phase 3: video encode (1080p H.264 >= 4x realtime on the GPU, >= 1x on the CPU)
// ------------------------------------------------------------------------------------------

/// Long enough that per-job start-up (worker, GPU session) doesn't dominate.
const BENCH_SECONDS: i32 = 30;
const BENCH_FPS: i32 = 30;

/// A 1080p30 H.264 clip (OpenH264, ~8 Mbps) with moving detail, made once per run.
fn make_1080p(path: &Path) {
    use rsmpeg::avcodec::{AVCodec, AVCodecContext};
    use rsmpeg::avformat::AVFormatContextOutput;
    use rsmpeg::avutil::{AVFrame, ra};
    use rsmpeg::error::RsmpegError;
    use rsmpeg::ffi;
    use std::ffi::CString;
    let (w, h) = (1920, 1080);
    let name = CString::new(path.to_str().unwrap()).unwrap();
    let mut out = AVFormatContextOutput::builder().format_name(c"matroska").filename(&name).build().unwrap();
    let codec = AVCodec::find_encoder_by_name(c"libopenh264").expect("OpenH264");
    let mut enc = AVCodecContext::new(&codec);
    enc.set_width(w);
    enc.set_height(h);
    enc.set_pix_fmt(ffi::AV_PIX_FMT_YUV420P);
    enc.set_time_base(ra(1, BENCH_FPS));
    enc.set_framerate(ra(BENCH_FPS, 1));
    enc.set_gop_size(BENCH_FPS * 2);
    enc.set_bit_rate(8_000_000);
    enc.set_flags(enc.flags | ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32);
    // OpenH264 runs in parallel across slices only.
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16) as i32;
    // SAFETY: plain fields on an unopened context.
    unsafe {
        (*enc.as_mut_ptr()).thread_count = threads;
        (*enc.as_mut_ptr()).slices = threads;
    }
    enc.open(None).unwrap();
    {
        let mut st = out.new_stream();
        st.set_codecpar(enc.extract_codecpar());
        st.set_time_base(enc.time_base);
    }
    out.write_header(&mut None).unwrap();
    let drain = |enc: &mut AVCodecContext, out: &mut AVFormatContextOutput| loop {
        match enc.receive_packet() {
            Ok(mut p) => {
                p.rescale_ts(enc.time_base, out.streams()[0].time_base);
                p.set_stream_index(0);
                out.interleaved_write_frame(&mut p).unwrap();
            }
            Err(RsmpegError::EncoderDrainError | RsmpegError::EncoderFlushedError) => return,
            Err(e) => panic!("{e}"),
        }
    };
    for n in 0..BENCH_SECONDS * BENCH_FPS {
        let mut f = AVFrame::new();
        f.set_format(ffi::AV_PIX_FMT_YUV420P);
        f.set_width(w);
        f.set_height(h);
        f.alloc_buffer().unwrap();
        // SAFETY: planes allocated for w x h yuv420p.
        unsafe {
            for (plane, (pw, ph)) in [(w, h), (w / 2, h / 2), (w / 2, h / 2)].into_iter().enumerate() {
                let ls = f.linesize[plane] as isize;
                for y in 0..ph {
                    let row = f.data[plane].offset(y as isize * ls);
                    for x in 0..pw {
                        // Moving diagonal bands plus a hash: neither flat nor pure noise.
                        let hash = ((x * 7919) ^ (y * 104729) ^ (n * 31)) & 31;
                        let v = if plane == 0 { (x + y + n * 6) / 3 + hash } else { 128 + ((x - n) & 15) };
                        *row.offset(x as isize) = v as u8;
                    }
                }
            }
        }
        f.set_pts(n as i64);
        enc.send_frame(Some(&f)).unwrap();
        drain(&mut enc, &mut out);
    }
    enc.send_frame(None).unwrap();
    drain(&mut enc, &mut out);
    out.write_trailer().unwrap();
}

/// `khepri --worker` re-encoding `src` to MP4 with `gpu_encoder` ("none" = OpenH264); returns
/// the method it reports. The output is deleted.
fn worker_encode(src: &Path, gpu_encoder: &str) -> String {
    use std::io::Write;
    let job = serde_json::json!({
        "job_id": "01KGT3ST7WRKR0000000000ABC",
        "op": "convert",
        "inputs": [src],
        "target": "mp4",
        "options": { "reencode": true, "gpu_encoder": gpu_encoder },
    });
    let mut child =
        Command::new(BIN).arg("--worker").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(format!("{job}\n").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    let done: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().last().unwrap()).unwrap();
    std::fs::remove_file(done["output"].as_str().unwrap()).unwrap();
    done["method"].as_str().unwrap().to_owned()
}

/// Encode `n` copies at once; returns the wall time.
fn parallel(srcs: &[std::path::PathBuf], gpu_encoder: &str) -> Duration {
    let t = Instant::now();
    std::thread::scope(|s| {
        for src in srcs {
            s.spawn(move || worker_encode(src, gpu_encoder));
        }
    });
    t.elapsed()
}

#[test]
#[ignore = "perf: run in release with --ignored"]
fn phase3_video_encode() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let release = !cfg!(debug_assertions);
    let src = d.join("src.mkv");
    let t = Instant::now();
    make_1080p(&src);
    println!("1080p30 {BENCH_SECONDS} s source made in {:.1} s", t.elapsed().as_secs_f64());
    let realtime = |d: Duration| BENCH_SECONDS as f64 / d.as_secs_f64();

    let t = Instant::now();
    let method = worker_encode(&src, "none");
    let cpu = t.elapsed();
    println!(
        "CPU  1080p H.264 {:6.2} s = {:5.2}x realtime   target >= 1x   ({method})",
        cpu.as_secs_f64(),
        realtime(cpu)
    );

    // The GPU encoder `khepri info` reports (same probe + cache as the helper).
    let info = cmd(d).args(["--json", "info"]).stdout(Stdio::piped()).output().unwrap();
    let report: khepri_core::gpu::GpuReport = serde_json::from_slice(&info.stdout).unwrap();
    let best = report.best(khepri_core::gpu::VideoCodec::H264).map(|e| e.encoder.clone());
    let mut gpu = None;
    if let Some(g) = &best {
        let t = Instant::now();
        let method = worker_encode(&src, g);
        let one = t.elapsed();
        assert!(method.contains(g.as_str()), "{method}");
        println!(
            "GPU  1080p H.264 {:6.2} s = {:5.2}x realtime   target >= 4x   ({method})",
            one.as_secs_f64(),
            realtime(one)
        );
        // Pool size (PLAN.md open question): total throughput with 1, 2, 3 at once.
        let copies: Vec<_> = (0..3)
            .map(|i| {
                let p = d.join(format!("src{i}.mkv"));
                std::fs::copy(&src, &p).unwrap();
                p
            })
            .collect();
        for n in 1..=3 {
            let wall = parallel(&copies[..n], g);
            println!(
                "GPU  {n} at once   {:6.2} s wall = {:5.2}x realtime total",
                wall.as_secs_f64(),
                n as f64 * realtime(wall)
            );
        }
        gpu = Some(one);
    } else {
        println!("GPU  no H.264 GPU encoder here ({:?})", report.error);
    }
    if release {
        assert!(realtime(cpu) >= 1.0, "CPU {cpu:?}");
        if let Some(g) = gpu {
            assert!(realtime(g) >= 4.0, "GPU {g:?}");
        }
    }
}

/// Phase 4: "100 photos < 20 s on 8 cores" with every worker sandboxed (cgroup, Landlock,
/// seccomp). 100 noisy 12 MP JPEGs -> WebP in one batch through the helper. Debug builds also
/// run it with every layer forced off (`KHEPRI_SANDBOX_FORCE_MISSING=all`, debug-only) to
/// show the sandbox's share; release builds can't turn it off, so they report the total.
#[test]
#[ignore = "perf: run in release with --ignored"]
fn phase4_sandboxed_photo_batch() {
    const N: usize = 100;
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    let src = d.join("src.jpg");
    {
        khepri_engines::image::init().unwrap();
        let band = || rs_vips::VipsImage::gaussnoise(4000, 3000).unwrap();
        let img = rs_vips::VipsImage::bandjoin(&[band(), band(), band()]).unwrap();
        img.cast(rs_vips::enums::BandFormat::Uchar).unwrap().jpegsave(src.to_str().unwrap()).unwrap();
    }
    let run = |label: &str, env: &[(&str, &str)]| {
        let work = d.join(label);
        std::fs::create_dir(&work).unwrap();
        let files: Vec<String> = (0..N)
            .map(|i| {
                let p = work.join(format!("p{i:03}.jpg"));
                std::fs::copy(&src, &p).unwrap();
                p.to_string_lossy().into_owned()
            })
            .collect();
        let state = d.join(format!("{label}-state"));
        let mut c = cmd(&state);
        c.envs(env.iter().copied()).arg("convert").args(&files).args(["--to", "webp"]);
        let t = timed(&mut c);
        let made = std::fs::read_dir(&work)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().extension().is_some_and(|x| x == "webp"))
            .count();
        assert_eq!(made, N, "{label}: every photo converted");
        std::fs::remove_dir_all(&work).unwrap();
        t
    };
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0);
    let on = run("sandboxed", &[]);
    println!(
        "{N} x 12 MP JPEG -> WebP, sandboxed: {:.2} s on {cores} threads   target < 20 s on 8 cores",
        on.as_secs_f64()
    );
    if cfg!(debug_assertions) {
        let off = run("unsandboxed", &[("KHEPRI_SANDBOX_FORCE_MISSING", "all")]);
        println!("  same with every sandbox layer off: {:.2} s (debug build)", off.as_secs_f64());
    } else {
        assert!(on < Duration::from_secs(20), "{on:?}");
    }
}
