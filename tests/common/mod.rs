//! Shared helpers for the CLI suites: run `spindle --json`, read its events, probe outputs.
#![allow(dead_code)]

use serde_json::Value;
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

/// Final event of a single-file job.
#[derive(Debug)]
pub enum Outcome {
    Done { output: PathBuf, method: String },
    Failed { code: String, detail: String },
}

/// Run `spindle --json <args>` in `cwd`; returns the last done/failed event.
pub fn spindle(cwd: &Path, args: &[&std::ffi::OsStr]) -> Outcome {
    spindle_env(cwd, args, &[])
}

/// Same, with extra environment variables.
///
/// Each call gets its own helper: a private socket and state folder (never the user's real
/// helper or history) and a short idle time, so it exits right after. The helper inherits
/// this environment, and its workers too (`SPINDLE_FAKE_FREE_SPACE` etc. reach them).
pub fn spindle_env(cwd: &Path, args: &[&std::ffi::OsStr], env: &[(&str, &str)]) -> Outcome {
    let session = tempfile::tempdir().expect("session dir");
    let out = Command::new(env!("CARGO_BIN_EXE_spindle"))
        .current_dir(cwd)
        .arg("--json")
        .args(args)
        .env("SPINDLE_SOCKET", session.path().join("k.sock"))
        .env("SPINDLE_STATE_DIR", session.path().join("state"))
        .env("SPINDLE_IDLE_MS", "300")
        .envs(env.iter().copied())
        .output()
        .expect("run spindle");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .rfind(|v| matches!(v["type"].as_str(), Some("done" | "failed")))
        .unwrap_or_else(|| {
            panic!("no result event; stdout={stdout} stderr={}", String::from_utf8_lossy(&out.stderr))
        });
    match last["type"].as_str() {
        Some("done") => {
            assert!(out.status.success(), "done but exit {:?}", out.status);
            Outcome::Done {
                output: cwd.join(last["output"].as_str().expect("utf-8 output path")),
                method: last["method"].as_str().unwrap_or("").to_owned(),
            }
        }
        _ => {
            assert!(!out.status.success(), "failed but exit 0");
            Outcome::Failed {
                code: last["code"].as_str().unwrap_or("").to_owned(),
                detail: last["detail"].as_str().unwrap_or("").to_owned(),
            }
        }
    }
}

/// Every entry under `dir` (relative, sorted), folders with a trailing '/'.
pub fn tree(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
            let m = std::fs::symlink_metadata(&p).unwrap();
            if m.is_dir() {
                out.push(format!("{rel}/"));
                walk(base, &p, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// Media facts via FFmpeg: (has video, has audio, duration seconds).
pub fn probe_av(path: &Path) -> Option<(bool, bool, f64)> {
    use rsmpeg::avformat::AVFormatContextInput;
    use rsmpeg::ffi;
    let c = CString::new(path.to_str()?).ok()?;
    let ctx = AVFormatContextInput::open(&c).ok()?;
    // rsmpeg's streams() is UB on zero streams; see engines/src/ff.rs.
    if unsafe { (*ctx.as_ptr()).nb_streams } == 0 {
        return Some((false, false, 0.0));
    }
    let mut v = false;
    let mut a = false;
    for s in ctx.streams() {
        let attached = s.disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32 != 0;
        match s.codecpar().codec_type {
            ffi::AVMEDIA_TYPE_VIDEO if !attached => v = true,
            ffi::AVMEDIA_TYPE_AUDIO => a = true,
            _ => {}
        }
    }
    // SAFETY: plain field read.
    let d = unsafe { (*ctx.as_ptr()).duration } as f64 / ffi::AV_TIME_BASE as f64;
    Some((v, a, d))
}

/// The main video stream (first one that isn't a cover image).
#[derive(Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub codec: String,
    pub width: i32,
    pub height: i32,
    /// Display rotation in degrees from the display matrix (0 if none), rounded.
    pub rotation: i32,
}

pub fn video_info(path: &Path) -> Option<VideoInfo> {
    use rsmpeg::avformat::AVFormatContextInput;
    use rsmpeg::ffi;
    let c = CString::new(path.to_str()?).ok()?;
    let ctx = AVFormatContextInput::open(&c).ok()?;
    if unsafe { (*ctx.as_ptr()).nb_streams } == 0 {
        return None;
    }
    let s = ctx.streams().iter().find(|s| {
        s.codecpar().codec_type == ffi::AVMEDIA_TYPE_VIDEO
            && s.disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32 == 0
    })?;
    let par = s.codecpar();
    // SAFETY: side data of a valid parameter set; a display matrix is 9 i32s.
    let rotation = unsafe {
        let sd = ffi::av_packet_side_data_get(
            par.coded_side_data,
            par.nb_coded_side_data,
            ffi::AV_PKT_DATA_DISPLAYMATRIX,
        );
        if sd.is_null() { 0.0 } else { ffi::av_display_rotation_get((*sd).data as *const i32) }
    };
    let rotation = if rotation.is_nan() { 0 } else { rotation.round() as i32 };
    Some(VideoInfo {
        // SAFETY: static string per codec id.
        codec: unsafe { CStr::from_ptr(ffi::avcodec_get_name(par.codec_id)) }.to_string_lossy().into_owned(),
        width: par.width,
        height: par.height,
        rotation,
    })
}

pub fn codec_names(path: &Path) -> Vec<String> {
    use rsmpeg::avformat::AVFormatContextInput;
    use rsmpeg::ffi;
    let c = CString::new(path.to_str().unwrap()).unwrap();
    let ctx = AVFormatContextInput::open(&c).unwrap();
    if unsafe { (*ctx.as_ptr()).nb_streams } == 0 {
        return Vec::new();
    }
    ctx.streams()
        .iter()
        // SAFETY: static string per codec id.
        .map(|s| {
            unsafe { CStr::from_ptr(ffi::avcodec_get_name(s.codecpar().codec_id)) }
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// Image dimensions as displayed (EXIF orientation applied), first frame.
pub fn image_dims(path: &Path) -> Option<(i32, i32)> {
    let bytes = std::fs::read(path).ok()?;
    let fmt = spindle_core::detect(&bytes, path.file_name())?.format;
    match fmt {
        // libvips here can't read BMP/ICO (ImageMagick loader blocked): read the headers.
        spindle_core::Format::Bmp => {
            let w = i32::from_le_bytes(bytes.get(18..22)?.try_into().ok()?);
            let h = i32::from_le_bytes(bytes.get(22..26)?.try_into().ok()?);
            Some((w, h.abs()))
        }
        spindle_core::Format::Ico => {
            // Largest entry; a 0 byte means 256.
            let n = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
            (0..n)
                .map(|i| {
                    let e = 6 + 16 * i;
                    let d = |b: u8| if b == 0 { 256 } else { b as i32 };
                    (d(bytes[e]), d(bytes[e + 1]))
                })
                .max_by_key(|(w, h)| w * h)
        }
        _ => {
            spindle_engines::image::init().ok()?;
            let img = rs_vips::VipsImage::new_from_buffer(&bytes, "").ok()?;
            let orient = img.get_int("orientation").unwrap_or(1);
            let (w, h) = (img.get_width(), img.get_page_height());
            Some(if (5..=8).contains(&orient) { (h, w) } else { (w, h) })
        }
    }
}

/// Run one job directly in `spindle --worker` (no helper), in `cwd`: `op` is the CLI-style
/// operation (`["convert", "--to", "png"]`, `["extract", "--folder"]`). Used where the test
/// must own the process doing the work (memory measurement). The output is reserved and
/// committed with the helper's own code (`spindle_helper::output`), as in a real job.
pub fn worker_job(cwd: &Path, op: &[&str], file: &str) -> Outcome {
    use std::io::Write;
    let input = cwd.join(file);
    let mut job =
        serde_json::json!({ "job_id": "01KGT3ST7WRKR0000000000ABC", "inputs": [input], "options": {} });
    match op {
        ["convert", "--to", t] => {
            job["op"] = "convert".into();
            job["target"] = (*t).into();
        }
        ["extract", rest @ ..] => {
            job["op"] = "extract".into();
            job["options"]["mode"] = (if rest.contains(&"--folder") { "folder" } else { "smart" }).into();
        }
        other => panic!("unsupported op {other:?}"),
    }
    let spec: spindle_core::protocol::JobSpec = serde_json::from_value(job.clone()).expect("job spec");
    let pending = spindle_helper::output::prepare(&spec, None, spindle_platform::PATH_RULES)
        .expect("reserve output")
        .expect("job has an output");
    job["options"]["output"] = serde_json::json!(pending.part());
    let mut child = Command::new(env!("CARGO_BIN_EXE_spindle"))
        .current_dir(cwd)
        .arg("--worker")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("run worker");
    child.stdin.take().unwrap().write_all(format!("{job}\n").as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let last = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .rfind(|v| matches!(v["type"].as_str(), Some("done" | "failed")))
        .unwrap_or_else(|| panic!("worker gave no result (exit {:?})", out.status));
    match last["type"].as_str() {
        Some("done") => {
            let reported = PathBuf::from(last["output"].as_str().unwrap());
            let output = pending.commit(&reported, None).expect("commit output");
            Outcome::Done { output, method: last["method"].as_str().unwrap_or("").to_owned() }
        }
        _ => Outcome::Failed {
            code: last["code"].as_str().unwrap_or("").to_owned(),
            detail: last["detail"].as_str().unwrap_or("").to_owned(),
        },
    }
}
