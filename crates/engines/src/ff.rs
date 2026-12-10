//! Shared FFmpeg plumbing: Rust-owned I/O (custom AVIOContext), the demuxer for each
//! detected format, output setup, logging.

use crate::readahead::ReadAhead;
use crate::{EngineError, Input, Output, TrackedOutput, WriteErrors};
use rsmpeg::avformat::{AVFormatContextOutput, AVIOContextContainer, AVIOContextCustom};
use rsmpeg::avutil::AVMem;
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use spindle_core::{ErrorCode, Format};
use std::ffi::CStr;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

/// 1 MiB: measured ~8% faster than 64 KiB on a 1 GB remux (btrfs, 2026-11-21).
const IO_BUF: usize = 1024 * 1024;

/// `rsmpeg` 0.18's `streams()` builds a slice from a NULL pointer when a file has no
/// streams (undefined behaviour; it aborts in debug builds). Call this first, always.
pub(crate) fn require_streams(ctx: &rsmpeg::avformat::AVFormatContextInput) -> Result<(), EngineError> {
    // SAFETY: plain field read on an open context.
    if unsafe { (*ctx.as_ptr()).nb_streams } == 0 {
        return Err(EngineError::new(ErrorCode::NoStream, "the file contains no streams"));
    }
    Ok(())
}

pub(crate) fn err(code: ErrorCode, what: &str) -> impl Fn(RsmpegError) -> EngineError + '_ {
    move |e| EngineError::new(code, format!("{what}: {e}"))
}

/// How FFmpeg is built here: shown in About, and lets CI refuse a GPL build for release.
pub fn ffmpeg_license() -> String {
    // SAFETY: returns a static string.
    unsafe { CStr::from_ptr(ffi::avcodec_license()) }.to_string_lossy().into_owned()
}

/// Once per process: FFmpeg logs only errors (warnings about damaged packets would flood
/// stderr). Routing into Spindle's own log comes with the helper.
pub(crate) fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: sets a global integer.
    ONCE.call_once(|| unsafe { ffi::av_log_set_level(ffi::AV_LOG_ERROR as i32) });
}

pub(crate) fn seek_to(s: &mut dyn Seek, offset: i64, whence: i32) -> i64 {
    let whence = whence & !(ffi::AVSEEK_FORCE as i32);
    let r = if whence == ffi::AVSEEK_SIZE as i32 {
        (|| {
            let here = s.stream_position()?;
            let end = s.seek(SeekFrom::End(0))?;
            s.seek(SeekFrom::Start(here))?;
            Ok::<_, std::io::Error>(end)
        })()
    } else {
        let pos = match whence {
            0 => SeekFrom::Start(offset.max(0) as u64),
            1 => SeekFrom::Current(offset),
            _ => SeekFrom::End(offset),
        };
        s.seek(pos)
    };
    r.map(|p| p as i64).unwrap_or(ffi::AVERROR(ffi::EIO) as i64)
}

pub(crate) fn input_io(input: Box<dyn Input>) -> Result<AVIOContextCustom, EngineError> {
    // Read-ahead thread: disk reads overlap demuxing (1 GB remux measured in perf.md).
    let ra = ReadAhead::new(input)
        .map_err(|e| EngineError::new(crate::io_code(&e), format!("read-ahead: {e}")))?;
    let len = ra.len() as i64;
    let input = Arc::new(Mutex::new(ra));
    let reader = input.clone();
    Ok(AVIOContextCustom::alloc_context(
        AVMem::new(IO_BUF),
        false,
        Vec::new(),
        Some(Box::new(move |_, buf| {
            let mut r = reader.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                match r.read(buf) {
                    Ok(0) => return ffi::AVERROR_EOF,
                    Ok(n) => return n as i32,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => return ffi::AVERROR(ffi::EIO),
                }
            }
        })),
        None,
        Some(Box::new(move |_, offset, whence| {
            // Size queries: answered from the length known at open, no seeking.
            if whence & ffi::AVSEEK_SIZE as i32 != 0 {
                return len;
            }
            let mut s = input.lock().unwrap_or_else(|p| p.into_inner());
            seek_to(&mut *s, offset, whence)
        })),
    ))
}

pub(crate) fn output_io(output: Box<dyn Output>) -> (AVIOContextCustom, WriteErrors) {
    let (tracked, errors) = TrackedOutput::new(output);
    let out = Arc::new(Mutex::new(tracked));
    let writer = out.clone();
    let io = AVIOContextCustom::alloc_context(
        AVMem::new(IO_BUF),
        true,
        Vec::new(),
        None,
        Some(Box::new(move |_, buf| {
            let mut w = writer.lock().unwrap_or_else(|p| p.into_inner());
            match w.write_all(buf) {
                Ok(()) => buf.len() as i32,
                Err(_) => ffi::AVERROR(ffi::EIO),
            }
        })),
        Some(Box::new(move |_, offset, whence| {
            let mut s = out.lock().unwrap_or_else(|p| p.into_inner());
            seek_to(&mut *s, offset, whence)
        })),
    );
    (io, errors)
}

/// FFmpeg demuxer for a detected format (no probing of other demuxers).
pub(crate) fn demuxer(f: Format) -> Option<&'static CStr> {
    use Format::*;
    Some(match f {
        Mp3 => c"mp3",
        Wav => c"wav",
        Flac => c"flac",
        Ogg | Opus => c"ogg",
        M4a | Mp4 | Mov | M4v | ThreeGp => c"mov",
        Aac => c"aac",
        Wma | Wmv => c"asf",
        Aiff => c"aiff",
        Mkv | WebM => c"matroska",
        Avi => c"avi",
        Flv => c"flv",
        Ts => c"mpegts",
        _ => return None,
    })
}

pub(crate) fn open_output(
    muxer: &CStr,
    output: Box<dyn Output>,
) -> Result<(AVFormatContextOutput, WriteErrors), EngineError> {
    let (io, errors) = output_io(output);
    let ctx = AVFormatContextOutput::builder()
        .format_name(muxer)
        .io_context(AVIOContextContainer::Custom(io))
        .build()
        .map_err(err(ErrorCode::EngineMissing, "muxer"))?;
    Ok((ctx, errors))
}
