//! `make-fixtures <dir>`: regenerates the committed test fixtures from code.
//!
//! Dev tool only (never shipped). Uses libvips, the dev FFmpeg's encoders and Spindle's own
//! engines. Every file stays under 1 MB except where noted. Formats that can't be generated
//! here (HEIC: no HEVC encoder; RAR: no free writer; CAB) can be dropped into the folders by
//! hand: the conversion and safety suites test whatever files they find.

use rs_vips::VipsImage;
use rs_vips::enums::BandFormat;
use rs_vips::voption::{Setter, VOption};
use rsmpeg::avcodec::{AVCodec, AVCodecContext};
use rsmpeg::avformat::AVFormatContextOutput;
use rsmpeg::avutil::{AVChannelLayout, AVDictionary, AVFrame, ra};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use spindle_core::{ArchiveKind, Format, detect};
use spindle_engines::{Options, archive::pack_for_fixtures, compress, convert};
use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const MAX_FIXTURE: u64 = 1024 * 1024;
/// Allowed above 1 MB: the 200k-entry archive can't be made smaller with gzip.
const SIZE_EXCEPTIONS: &[&str] = &["entries-200k.tar.gz"];

fn write(dir: &Path, name: &str, bytes: &[u8]) {
    fs::write(dir.join(name), bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
}

// ------------------------------------------------------------------------------------------
// Images
// ------------------------------------------------------------------------------------------

fn gradient(w: i32, h: i32, bands: i32) -> VipsImage {
    let mut v = Vec::with_capacity((w * h * bands) as usize);
    for y in 0..h {
        for x in 0..w {
            let px =
                [(x * 255 / w) as u8, (y * 255 / h) as u8, ((x + y) * 2) as u8, (255 - y * 255 / h) as u8];
            v.extend_from_slice(&px[..bands as usize]);
        }
    }
    VipsImage::new_from_memory_copy(&v, w, h, bands, BandFormat::Uchar).unwrap()
}

fn engine(bytes: &[u8], name: &str, target: Format) -> Vec<u8> {
    let detected = detect(bytes, Some(OsStr::new(name))).expect("detected");
    let out = tempfile_file();
    let mut back = out.try_clone().unwrap();
    convert(
        Box::new(Cursor::new(bytes.to_vec())),
        detected,
        target,
        &Options::new(),
        Box::new(out),
        &mut |_| {},
    )
    .unwrap_or_else(|e| panic!("{name} -> {target:?}: {e}"));
    let mut v = Vec::new();
    back.seek(SeekFrom::Start(0)).unwrap();
    back.read_to_end(&mut v).unwrap();
    v
}

fn tempfile_file() -> fs::File {
    let dir = std::env::temp_dir().join(format!("spindle-fixtures-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("t{}", rand_suffix()));
    let f = fs::OpenOptions::new().read(true).write(true).create_new(true).open(&p).unwrap();
    fs::remove_file(&p).unwrap(); // unlinked, still open
    f
}

fn rand_suffix() -> u128 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed) as u128
}

fn animated_gif(frames: i32, w: i32, h: i32) -> Vec<u8> {
    let imgs: Vec<_> = (0..frames)
        .map(|i| {
            let px: Vec<u8> =
                std::iter::repeat_n([(i * 80) as u8, 40, 255 - (i * 80) as u8], (w * h) as usize)
                    .flatten()
                    .collect();
            VipsImage::new_from_memory_copy(&px, w, h, 3, BandFormat::Uchar).unwrap()
        })
        .collect();
    let mut strip =
        VipsImage::arrayjoin_with_opts(&imgs, VOption::new().set("across", 1)).unwrap().copy().unwrap();
    strip.set_int("page-height", h).unwrap();
    strip.set_array_int("delay", &vec![200; frames as usize]).ok();
    strip.gifsave_buffer().unwrap()
}

fn images(dir: &Path) {
    let photo = gradient(320, 240, 3);
    let png = photo.write_to_buffer(".png").unwrap();
    write(dir, "photo.png", &png);
    write(dir, "photo.jpg", &photo.write_to_buffer(".jpg[Q=85]").unwrap());
    write(dir, "photo.webp", &photo.write_to_buffer(".webp[Q=80]").unwrap());
    write(dir, "photo.tiff", &photo.write_to_buffer(".tif[compression=deflate]").unwrap());
    write(
        dir,
        "photo.avif",
        &photo.heifsave_buffer_with_opts(VOption::new().set("compression", "av1").set("effort", 2)).unwrap(),
    );
    write(dir, "photo.bmp", &engine(&png, "photo.png", Format::Bmp));
    write(dir, "with space.jpg", &photo.write_to_buffer(".jpg[Q=80]").unwrap());
    write(dir, "हिंदी photo 😀.png", &png);

    // Portrait shot stored landscape with EXIF orientation 6 (rotate 90° to display).
    let mut rotated = gradient(400, 200, 3).copy().unwrap();
    rotated.set_int("orientation", 6).unwrap();
    write(dir, "rotated.jpg", &rotated.jpegsave_buffer().unwrap());

    write(dir, "alpha.png", &gradient(200, 150, 4).write_to_buffer(".png").unwrap());
    let icon_src = gradient(64, 64, 4).write_to_buffer(".png").unwrap();
    write(dir, "icon.ico", &engine(&icon_src, "i.png", Format::Ico));
    write(dir, "still.gif", &gradient(160, 120, 3).gifsave_buffer().unwrap());
    let gif = animated_gif(3, 96, 64);
    write(dir, "animated.gif", &gif);
    write(dir, "animated.webp", &engine(&gif, "a.gif", Format::WebP));
    write(
        dir,
        "drawing.svg",
        br##"<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="200" height="120" viewBox="0 0 200 120">
  <rect width="200" height="120" fill="#2a6"/><circle cx="100" cy="60" r="40" fill="#fc3"/>
</svg>
"##,
    );
}

// ------------------------------------------------------------------------------------------
// Audio / video
// ------------------------------------------------------------------------------------------

#[derive(Default)]
struct Av<'a> {
    muxer: &'a CStr,
    video: Option<&'a CStr>,
    audio: Option<&'a CStr>,
    seconds: f64,
    /// Number of video frames (default: seconds * fps). 0 = a video stream with no frames.
    frames: Option<i32>,
    tags: &'a [(&'a CStr, &'a str)],
    mux_options: &'a [(&'a CStr, &'a CStr)],
    /// Add a SubRip subtitle stream with two cues.
    subtitle: bool,
    /// Frame size (default W x H).
    size: Option<(i32, i32)>,
    /// 10-bit 4:2:0 instead of 8-bit.
    ten_bit: bool,
    /// Variable frame rate: frames alternate 40 ms and 120 ms.
    vfr: bool,
    /// Display rotation in degrees (phone clips: the stream's display matrix).
    rotation: Option<f64>,
    /// Encoder options.
    codec_options: &'a [(&'a CStr, &'a CStr)],
}

const W: i32 = 160;
const H: i32 = 120;
const FPS: i32 = 25;

fn drain(enc: &mut AVCodecContext, out: &mut AVFormatContextOutput, stream: usize) {
    loop {
        match enc.receive_packet() {
            Ok(mut p) => {
                let tb = out.streams()[stream].time_base;
                p.rescale_ts(enc.time_base, tb);
                p.set_stream_index(stream as i32);
                out.interleaved_write_frame(&mut p).unwrap();
            }
            Err(RsmpegError::EncoderDrainError | RsmpegError::EncoderFlushedError) => return,
            Err(e) => panic!("encode: {e}"),
        }
    }
}

/// Write one sample (−1..1) for channel `c` at index `i` in any common sample format.
///
/// # Safety
/// `f` must hold at least `i + 1` samples per channel in format `fmt`.
unsafe fn put(f: &mut AVFrame, fmt: i32, channels: usize, c: usize, i: usize, v: f32) {
    use ffi::*;
    let planar = unsafe { av_sample_fmt_is_planar(fmt) } != 0;
    let (plane, idx) = if planar { (c, i) } else { (0, i * channels + c) };
    let base = f.data[plane];
    unsafe {
        match fmt {
            x if x == AV_SAMPLE_FMT_FLT || x == AV_SAMPLE_FMT_FLTP => *(base as *mut f32).add(idx) = v,
            x if x == AV_SAMPLE_FMT_S16 || x == AV_SAMPLE_FMT_S16P => {
                *(base as *mut i16).add(idx) = (v * 32767.0) as i16
            }
            x if x == AV_SAMPLE_FMT_S32 || x == AV_SAMPLE_FMT_S32P => {
                *(base as *mut i32).add(idx) = (v as f64 * 2147483647.0) as i32
            }
            x if x == AV_SAMPLE_FMT_DBL || x == AV_SAMPLE_FMT_DBLP => *(base as *mut f64).add(idx) = v as f64,
            other => panic!("sample format {other} not handled"),
        }
    }
}

fn av(spec: Av) -> Vec<u8> {
    let file = tempfile_path();
    let path = CString::new(file.to_str().unwrap()).unwrap();
    let mut out = AVFormatContextOutput::builder().format_name(spec.muxer).filename(&path).build().unwrap();
    let global = out.oformat().flags & ffi::AVFMT_GLOBALHEADER as i32 != 0;
    let mut next = 0;

    let (vw, vh) = spec.size.unwrap_or((W, H));
    let pix_fmt = if spec.ten_bit { ffi::AV_PIX_FMT_YUV420P10LE } else { ffi::AV_PIX_FMT_YUV420P };
    let mut venc = spec.video.map(|name| {
        let codec = AVCodec::find_encoder_by_name(name).unwrap_or_else(|| panic!("encoder {name:?}"));
        let mut v = AVCodecContext::new(&codec);
        v.set_width(vw);
        v.set_height(vh);
        v.set_pix_fmt(pix_fmt);
        // VFR: millisecond timestamps.
        v.set_time_base(if spec.vfr { ra(1, 1000) } else { ra(1, FPS) });
        v.set_framerate(ra(FPS, 1));
        v.set_gop_size(FPS);
        v.set_bit_rate(300_000);
        if global {
            v.set_flags(v.flags | ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32);
        }
        let mut opts: Option<AVDictionary> = None;
        for (k, val) in spec.codec_options {
            opts = Some(match opts.take() {
                None => AVDictionary::new(k, val, 0),
                Some(d) => d.set(k, val, 0),
            });
        }
        v.open(opts).unwrap();
        let mut st = out.new_stream();
        st.set_codecpar(v.extract_codecpar());
        st.set_time_base(v.time_base);
        if let Some(deg) = spec.rotation {
            // SAFETY: the side-data entry is allocated with a display matrix's size and filled
            // by av_display_rotation_set.
            unsafe {
                let p = st.codecpar_mut().as_mut_ptr();
                let sd = ffi::av_packet_side_data_new(
                    &mut (*p).coded_side_data,
                    &mut (*p).nb_coded_side_data,
                    ffi::AV_PKT_DATA_DISPLAYMATRIX,
                    9 * 4,
                    0,
                );
                ffi::av_display_rotation_set((*sd).data as *mut i32, deg);
            }
        }
        next += 1;
        (v, next - 1)
    });
    let mut aenc = spec.audio.map(|name| {
        let codec = AVCodec::find_encoder_by_name(name).unwrap_or_else(|| panic!("encoder {name:?}"));
        let mut a = AVCodecContext::new(&codec);
        let rates = codec.supported_samplerates().unwrap_or(&[]);
        let rate = if rates.is_empty() || rates.contains(&44100) { 44100 } else { rates[0] };
        let fmts = a.get_supported_sample_fmts(Some(&codec)).unwrap();
        let fmt = fmts.first().copied().unwrap_or(ffi::AV_SAMPLE_FMT_S16);
        a.set_sample_rate(rate);
        a.set_sample_fmt(fmt);
        a.set_ch_layout(AVChannelLayout::from_nb_channels(2).into_inner());
        a.set_time_base(ra(1, rate));
        a.set_bit_rate(96_000);
        if global {
            a.set_flags(a.flags | ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32);
        }
        a.open(None).unwrap();
        let mut st = out.new_stream();
        st.set_codecpar(a.extract_codecpar());
        st.set_time_base(a.time_base);
        next += 1;
        (a, next - 1)
    });
    let sub_index = spec.subtitle.then(|| {
        let index = out.streams().len();
        let mut st = out.new_stream();
        // SAFETY: plain fields on a fresh stream.
        unsafe {
            let p = st.codecpar_mut().as_mut_ptr();
            (*p).codec_type = ffi::AVMEDIA_TYPE_SUBTITLE;
            (*p).codec_id = ffi::AV_CODEC_ID_SUBRIP;
        }
        st.set_time_base(ra(1, 1000));
        index
    });
    for (k, v) in spec.tags {
        let v = CString::new(*v).unwrap();
        // SAFETY: av_dict_set copies key and value.
        unsafe { ffi::av_dict_set(&mut (*out.as_mut_ptr()).metadata, k.as_ptr(), v.as_ptr(), 0) };
    }
    let mut opts: Option<AVDictionary> = None;
    for (k, v) in spec.mux_options {
        opts = Some(match opts.take() {
            None => AVDictionary::new(k, v, 0),
            Some(d) => d.set(k, v, 0),
        });
    }
    out.write_header(&mut opts).unwrap();

    if let Some((v, idx)) = venc.as_mut() {
        let mut frames = spec.frames.unwrap_or((spec.seconds * FPS as f64) as i32);
        if spec.vfr {
            frames = (spec.seconds * 1000.0 / 80.0) as i32; // 40 + 120 ms per pair
        }
        let (cw, ch) = ((vw + 1) / 2, (vh + 1) / 2);
        let mut pts = 0i64;
        for n in 0..frames {
            let mut f = AVFrame::new();
            f.set_format(pix_fmt);
            f.set_width(vw);
            f.set_height(vh);
            f.alloc_buffer().unwrap();
            // SAFETY: planes allocated for vw x vh 4:2:0 (chroma rounded up), 1 or 2 bytes
            // per sample.
            unsafe {
                for (plane, (w, h)) in [(vw, vh), (cw, ch), (cw, ch)].into_iter().enumerate() {
                    let ls = f.linesize[plane] as isize;
                    for y in 0..h {
                        for x in 0..w {
                            let val = if plane == 0 {
                                (x + y + n * 4) as u8
                            } else {
                                128u8.wrapping_add((n + x) as u8 / 3)
                            };
                            let row = f.data[plane].offset(y as isize * ls);
                            if spec.ten_bit {
                                *(row as *mut u16).offset(x as isize) = (val as u16) << 2;
                            } else {
                                *row.offset(x as isize) = val;
                            }
                        }
                    }
                }
            }
            f.set_pts(if spec.vfr { pts } else { n as i64 });
            pts += if n % 2 == 0 { 40 } else { 120 };
            v.send_frame(Some(&f)).unwrap();
            drain(v, &mut out, *idx);
        }
        v.send_frame(None).unwrap();
        drain(v, &mut out, *idx);
    }
    if let Some((a, idx)) = aenc.as_mut() {
        let rate = a.sample_rate;
        let fmt = a.sample_fmt;
        let frame_size = if a.frame_size > 0 { a.frame_size } else { 1024 };
        let total = (rate as f64 * spec.seconds) as i64;
        let mut pts = 0i64;
        while pts < total {
            let n = frame_size.min((total - pts) as i32).max(1);
            let n = if a.frame_size > 0 { frame_size } else { n };
            let mut f = AVFrame::new();
            f.set_format(fmt);
            f.set_sample_rate(rate);
            f.set_ch_layout(AVChannelLayout::from_nb_channels(2).into_inner());
            f.set_nb_samples(n);
            f.alloc_buffer().unwrap();
            for i in 0..n as usize {
                let t = (pts as f64 + i as f64) / rate as f64;
                let v = ((t * 2.0 * std::f64::consts::PI * 440.0).sin() * 0.3) as f32;
                // SAFETY: frame holds `n` samples per channel in `fmt`.
                unsafe {
                    put(&mut f, fmt, 2, 0, i, v);
                    put(&mut f, fmt, 2, 1, i, v * 0.8);
                }
            }
            f.set_pts(pts);
            pts += n as i64;
            a.send_frame(Some(&f)).unwrap();
            drain(a, &mut out, *idx);
        }
        a.send_frame(None).unwrap();
        drain(a, &mut out, *idx);
    }
    if let Some(si) = sub_index {
        for (i, text) in ["Hello", "नमस्ते"].iter().enumerate() {
            let mut p = rsmpeg::avcodec::AVPacket::new();
            // SAFETY: av_new_packet allocates `len` bytes that are then filled.
            unsafe {
                ffi::av_new_packet(p.as_mut_ptr(), text.len() as i32);
                std::ptr::copy_nonoverlapping(text.as_ptr(), (*p.as_mut_ptr()).data, text.len());
            }
            p.set_pts(i as i64 * 1000);
            p.set_dts(i as i64 * 1000);
            p.set_duration(900);
            p.set_stream_index(si as i32);
            let tb = out.streams()[si].time_base;
            p.rescale_ts(ra(1, 1000), tb);
            out.interleaved_write_frame(&mut p).unwrap();
        }
    }
    out.write_trailer().unwrap();
    drop(out);
    let bytes = fs::read(&file).unwrap();
    fs::remove_file(&file).unwrap();
    bytes
}

fn tempfile_path() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("spindle-fixtures-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir.join(format!("av{}", rand_suffix()))
}

fn audio(dir: &Path) {
    let tone = |muxer, enc| av(Av { muxer, audio: Some(enc), seconds: 2.0, ..Av::default() });
    write(dir, "tone.wav", &tone(c"wav", c"pcm_s16le"));
    write(dir, "tone.mp3", &tone(c"mp3", c"libmp3lame"));
    write(dir, "tone.flac", &tone(c"flac", c"flac"));
    write(dir, "tone.ogg", &tone(c"ogg", c"libvorbis"));
    write(dir, "tone.opus", &tone(c"opus", c"libopus"));
    write(dir, "tone.m4a", &tone(c"ipod", c"aac"));
    write(dir, "tone.aac", &tone(c"adts", c"aac"));
    write(dir, "tone.aiff", &tone(c"aiff", c"pcm_s16be"));
    write(dir, "tone.wma", &tone(c"asf", c"wmav2"));
    let tags: &[(&CStr, &str)] =
        &[(c"title", "गाना — Song"), (c"artist", "Spindle Tests"), (c"album", "Fixtures")];
    write(
        dir,
        "tagged.mp3",
        &av(Av { muxer: c"mp3", audio: Some(c"libmp3lame"), seconds: 2.0, tags, ..Av::default() }),
    );
    write(
        dir,
        "tagged.flac",
        &av(Av { muxer: c"flac", audio: Some(c"flac"), seconds: 2.0, tags, ..Av::default() }),
    );
}

fn video(dir: &Path) {
    let clip = |muxer, v, a| av(Av { muxer, video: Some(v), audio: Some(a), seconds: 2.0, ..Av::default() });
    write(dir, "clip.mp4", &clip(c"mp4", c"libopenh264", c"aac"));
    write(dir, "clip.mkv", &clip(c"matroska", c"libopenh264", c"aac"));
    write(dir, "clip.mov", &clip(c"mov", c"libopenh264", c"aac"));
    write(dir, "clip.webm", &clip(c"webm", c"libvpx-vp9", c"libopus"));
    write(dir, "clip.avi", &clip(c"avi", c"mpeg4", c"libmp3lame"));
    write(dir, "clip.wmv", &clip(c"asf", c"wmv2", c"wmav2"));
    write(dir, "clip.flv", &clip(c"flv", c"flv", c"libmp3lame"));
    write(dir, "clip.ts", &clip(c"mpegts", c"libopenh264", c"aac"));
    write(dir, "clip.3gp", &clip(c"3gp", c"libopenh264", c"aac"));
    let m4v_opts: &[(&CStr, &CStr)] = &[(c"brand", c"M4V ")];
    write(
        dir,
        "clip.m4v",
        &av(Av {
            muxer: c"mp4",
            video: Some(c"libopenh264"),
            audio: Some(c"aac"),
            seconds: 2.0,
            mux_options: m4v_opts,
            ..Av::default()
        }),
    );
    write(
        dir,
        "no-audio.mp4",
        &av(Av { muxer: c"mp4", video: Some(c"libopenh264"), seconds: 2.0, ..Av::default() }),
    );
    write(
        dir,
        "zero-length.mp4",
        &av(Av {
            muxer: c"mp4",
            video: Some(c"libopenh264"),
            frames: Some(0),
            seconds: 0.0,
            ..Av::default()
        }),
    );
    write(dir, "हिंदी clip 😀.mkv", &clip(c"matroska", c"libvpx-vp9", c"libopus"));
    write(dir, "h264-mp3.mkv", &clip(c"matroska", c"libopenh264", c"libmp3lame"));
    // Phase 3 step 8: what real files bring. AV1 (decoded by dav1d), 10-bit HEVC (phones),
    // a rotated phone clip (display matrix), odd dimensions (encoders need even), VFR.
    write(dir, "av1.mkv", &clip(c"matroska", c"libsvtav1", c"libopus"));
    let x265_quiet: &[(&CStr, &CStr)] = &[(c"x265-params", c"log-level=error")];
    write(
        dir,
        "hevc-10bit.mp4",
        &av(Av {
            muxer: c"mp4",
            video: Some(c"libx265"),
            audio: Some(c"aac"),
            seconds: 2.0,
            ten_bit: true,
            codec_options: x265_quiet,
            ..Av::default()
        }),
    );
    write(
        dir,
        "rotated.mov",
        &av(Av {
            muxer: c"mov",
            video: Some(c"libopenh264"),
            audio: Some(c"aac"),
            seconds: 2.0,
            rotation: Some(-90.0), // = shot in portrait, 90 degrees clockwise
            ..Av::default()
        }),
    );
    write(
        dir,
        "odd-dims.webm",
        &av(Av {
            muxer: c"webm",
            video: Some(c"libvpx-vp9"),
            audio: Some(c"libopus"),
            seconds: 2.0,
            size: Some((161, 121)),
            ..Av::default()
        }),
    );
    write(
        dir,
        "vfr.mkv",
        &av(Av {
            muxer: c"matroska",
            video: Some(c"libopenh264"),
            audio: Some(c"aac"),
            seconds: 2.0,
            vfr: true,
            ..Av::default()
        }),
    );
    write(
        dir,
        "subtitles.mkv",
        &av(Av {
            muxer: c"matroska",
            video: Some(c"libopenh264"),
            audio: Some(c"aac"),
            seconds: 2.0,
            subtitle: true,
            ..Av::default()
        }),
    );
}

// ------------------------------------------------------------------------------------------
// Archives
// ------------------------------------------------------------------------------------------

fn pack_bytes(inputs: &[PathBuf], kind: ArchiveKind) -> Vec<u8> {
    let out = tempfile_file();
    let mut back = out.try_clone().unwrap();
    compress(inputs, kind, Box::new(out), &mut |_| {}).unwrap();
    let mut v = Vec::new();
    back.seek(SeekFrom::Start(0)).unwrap();
    back.read_to_end(&mut v).unwrap();
    v
}

fn pack_fixture(inputs: &[PathBuf], format: &str, filter: Option<&str>) -> Vec<u8> {
    let out = tempfile_file();
    let mut back = out.try_clone().unwrap();
    pack_for_fixtures(inputs, format, filter, Box::new(out)).unwrap();
    let mut v = Vec::new();
    back.seek(SeekFrom::Start(0)).unwrap();
    back.read_to_end(&mut v).unwrap();
    v
}

/// A small tree: `sample/` with a subfolder, Unicode names, an empty folder.
fn sample_tree(root: &Path) -> PathBuf {
    let top = root.join("sample");
    fs::create_dir_all(top.join("docs")).unwrap();
    fs::create_dir_all(top.join("empty")).unwrap();
    fs::write(top.join("docs/readme.txt"), "Spindle sample archive.\n".repeat(20)).unwrap();
    fs::write(top.join("docs/हिंदी नोट 😀.txt"), "नमस्ते दुनिया\n").unwrap();
    fs::write(top.join("numbers.csv"), (0..200).map(|i| format!("{i},{}\n", i * i)).collect::<String>())
        .unwrap();
    fs::write(top.join("photo.png"), gradient(64, 48, 3).write_to_buffer(".png").unwrap()).unwrap();
    // Fixed mtimes so archives are reproducible.
    let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_763_700_000);
    for p in ["docs/readme.txt", "docs/हिंदी नोट 😀.txt", "numbers.csv", "photo.png"] {
        fs::File::options().write(true).open(top.join(p)).unwrap().set_modified(t).unwrap();
    }
    top
}

fn gz(bytes: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

fn archives(dir: &Path, scratch: &Path) {
    let top = sample_tree(scratch);
    let single = std::slice::from_ref(&top);
    write(dir, "sample.zip", &pack_bytes(single, ArchiveKind::Zip));
    write(dir, "sample.7z", &pack_bytes(single, ArchiveKind::SevenZ));
    write(dir, "sample.tar.gz", &pack_bytes(single, ArchiveKind::TarGz));
    write(dir, "sample.tar.zst", &pack_bytes(single, ArchiveKind::TarZst));
    write(dir, "sample.tar", &pack_fixture(single, "pax", None));
    write(dir, "sample.tar.bz2", &pack_fixture(single, "pax", Some("bzip2")));
    write(dir, "sample.tar.xz", &pack_fixture(single, "pax", Some("xz")));
    write(dir, "sample.iso", &pack_fixture(single, "iso9660", None));
    let loose: Vec<PathBuf> = ["numbers.csv", "photo.png", "docs"].iter().map(|p| top.join(p)).collect();
    write(dir, "loose-files.zip", &pack_bytes(&loose, ArchiveKind::Zip));
    write(dir, "notes.txt.gz", &gz("A single compressed text file.\n".repeat(50).as_bytes()));
}

fn docs(dir: &Path) {
    write(
        dir,
        "data.csv",
        b"name,score\nAsha,91\nRavi,78\n\xe0\xa4\xb8\xe0\xa5\x80\xe0\xa4\xa4\xe0\xa4\xbe,88\n",
    );
    write(dir, "notes.md", "# Notes\n\n- one\n- **two**\n\n`code`\n".as_bytes());
    write(dir, "notes.txt", "Plain text.\nनमस्ते.\n".as_bytes());
    write(dir, "readme with space.md", b"# Title\n\nBody.\n");
    // GitHub-flavoured Markdown with everything the engines must handle, including raw HTML
    // that must not run (script, event handler, meta refresh) and front matter.
    write(
        dir,
        "gfm.md",
        "---\ntitle: front matter\n---\n# हिंदी नोट 😀\n\n| Item | Qty |\n|------|----:|\n| चाय | 2 |\n| ~~coffee~~ | 0 |\n\n- [x] done\n- [ ] todo\n\n> [!NOTE]\n> An alert.\n\nFootnote here[^1].\n\n```rust\nfn main() {}\n```\n\n![photo](photo.png)\n\n<script>document.title='pwned'</script>\n<img src=x onerror=\"document.title='pwned'\">\n<meta http-equiv=\"refresh\" content=\"0;url=https://example.invalid\">\n\n[^1]: The note.\n"
            .as_bytes(),
    );
    // Markdown saved as Windows-1252 (Notepad on Western Windows, older editors).
    write(dir, "latin1.md", b"# Caf\xe9 cr\xe8me\n\nNa\xefve r\xe9sum\xe9.\n");
    // Markdown -> PDF: a local image in a subfolder (embedded), one that escapes the folder
    // and a remote one (both shown as their alt text), Hindi, emoji (system font fallback).
    let assets = dir.join("assets");
    fs::create_dir_all(&assets).unwrap();
    write(&assets, "chart.jpg", &gradient(320, 160, 3).write_to_buffer(".jpg[Q=80]").unwrap());
    write(
        dir,
        "report.md",
        "# Quarterly report\n\nनमस्ते 😀 — see the chart:\n\n![Sales chart](assets/chart.jpg)\n\n![escape](../images/photo.png) ![remote](https://example.invalid/x.png)\n\n| Q | Sales |\n|---|------:|\n| 1 | 10 |\n\n```\n#import \"@preview/x:1.0.0\"\n```\n"
            .as_bytes(),
    );
    // TXT -> PDF: many lines (several pages), tabs, one 3000-character line without spaces.
    let mut long = String::from("Long text\n\tindented with a tab\n");
    for i in 1..=180 {
        long.push_str(&format!("Line {i}: नमस्ते, the quick brown fox jumps over the lazy dog.\n"));
    }
    long.push_str(&"x".repeat(3000));
    long.push('\n');
    write(dir, "long.txt", long.as_bytes());
    // A long Markdown document: 50+ pages, mostly one long table (page breaks inside it).
    let mut book = String::from("# Inventory\n\n");
    for chapter in 1..=5 {
        book.push_str(&format!("## Section {chapter}\n\nSome text with **bold**, `code` and नमस्ते.\n\n| # | Item | Qty | Note |\n|--:|------|----:|------|\n"));
        for row in 1..=400 {
            book.push_str(&format!(
                "| {row} | item {chapter}-{row} | {} | note {} |\n",
                row * 7 % 100,
                row % 13
            ));
        }
        book.push('\n');
    }
    write(dir, "long-table.md", book.as_bytes());
    spreadsheets(dir);
    office(dir);
}

/// Office documents made once with Word and PowerPoint (`scripts/make-office-fixtures.ps1`,
/// committed in `crates/fixtures/static/`; protected ones use the password `spindle`), and a
/// truncated DOCX. Converted only where Office is installed (`tests/office`).
fn office(dir: &Path) {
    let report: &[u8] = include_bytes!("../static/report.docx");
    write(dir, "report.docx", report);
    write(dir, "report.odt", include_bytes!("../static/report.odt"));
    write(dir, "letter.rtf", include_bytes!("../static/letter.rtf"));
    write(dir, "deck.pptx", include_bytes!("../static/deck.pptx"));
    write(dir, "deck.odp", include_bytes!("../static/deck.odp"));
    write(dir, "protected.docx", include_bytes!("../static/protected.docx"));
    write(dir, "protected.pptx", include_bytes!("../static/protected.pptx"));
    write(dir, "corrupt.docx", &report[..report.len() / 2]);
}

/// CSV variants (encodings, delimiters, IDs that must stay text) and workbooks: multi-sheet
/// and single-sheet XLSX (rust_xlsxwriter), ODS (hand-built ZIP), and two made once with
/// Excel and committed in `crates/fixtures/static/`: an XLS (BIFF8) and a password-protected
/// XLSX (password `spindle`), which no Rust library writes.
fn spreadsheets(dir: &Path) {
    // Excel "CSV" on German Windows: Windows-1252, semicolons, decimal commas, sep= line.
    write(
        dir,
        "german.csv",
        b"sep=;\r\nName;Ort;Preis\r\nM\xfcller;K\xf6ln;1,50\r\nStra\xdfe;D\xfcsseldorf;2,20\r\n",
    );
    // Excel "Unicode Text": UTF-16 LE with BOM, tabs.
    let utf16: Vec<u8> =
        "\u{feff}नाम\tशहर\r\nसीता\tदिल्ली\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
    write(dir, "unicode-tabs.csv", &utf16);
    // Leading zeros, long IDs, a formula-looking cell: all must stay text.
    write(dir, "ids.csv", b"zip,phone,card,amount,note\n00742,+4930123456,1234567890123456789,-12.5,=1+1\n");

    use rust_xlsxwriter::{Format as Fmt, Formula, Workbook};
    let date = Fmt::new().set_num_format("yyyy-mm-dd");
    let mut book = Workbook::new();
    let s = book.add_worksheet().set_name("Summary").unwrap();
    s.write_string(0, 0, "item").unwrap();
    s.write_string(0, 1, "qty").unwrap();
    s.write_string(0, 2, "total").unwrap();
    s.write_string(1, 0, "tea").unwrap();
    s.write_number(1, 1, 3).unwrap();
    s.write_formula(1, 2, Formula::new("=B2*1.5").set_result("4.5")).unwrap();
    s.write_string(2, 0, "00123").unwrap();
    s.write_number(2, 1, 0.1 + 0.2).unwrap();
    s.write_boolean(2, 2, true).unwrap();
    let s = book.add_worksheet().set_name("हिंदी शीट").unwrap();
    // Starts at C3: the leading empty rows/columns must survive.
    s.write_string(2, 2, "नमस्ते 😀").unwrap();
    s.write_number(3, 3, 42).unwrap();
    let s = book.add_worksheet().set_name("Dates").unwrap();
    s.write_number_with_format(0, 0, 46371.0, &date).unwrap(); // 2026-12-15
    let s = book.add_worksheet().set_name("Empty").unwrap();
    let _ = s;
    write(dir, "workbook.xlsx", &book.save_to_buffer().unwrap());

    let mut single = Workbook::new();
    let s = single.add_worksheet();
    s.write_string(0, 0, "only").unwrap();
    s.write_number(1, 0, 1).unwrap();
    write(dir, "single-sheet.xlsx", &single.save_to_buffer().unwrap());

    let content = r#"<?xml version="1.0" encoding="UTF-8"?>
<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0" office:version="1.2"><office:body><office:spreadsheet>
<table:table table:name="Fruit"><table:table-row><table:table-cell office:value-type="string"><text:p>name</text:p></table:table-cell><table:table-cell office:value-type="string"><text:p>kg</text:p></table:table-cell></table:table-row><table:table-row><table:table-cell office:value-type="string"><text:p>आम</text:p></table:table-cell><table:table-cell office:value-type="float" office:value="2.5"><text:p>2.5</text:p></table:table-cell></table:table-row></table:table>
<table:table table:name="Notes"><table:table-row><table:table-cell office:value-type="string"><text:p>ok</text:p></table:table-cell></table:table-row></table:table>
</office:spreadsheet></office:body></office:document-content>"#;
    let manifest = r#"<?xml version="1.0" encoding="UTF-8"?>
<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0" manifest:version="1.2"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#;
    let ods = zip(&[
        stored("mimetype", b"application/vnd.oasis.opendocument.spreadsheet"),
        stored("content.xml", content.as_bytes()),
        stored("META-INF/manifest.xml", manifest.as_bytes()),
    ]);
    write(dir, "workbook.ods", &ods);

    write(dir, "legacy.xls", include_bytes!("../static/legacy.xls"));
    write(dir, "protected.xlsx", include_bytes!("../static/protected.xlsx"));
}

// ------------------------------------------------------------------------------------------
// Malicious
// ------------------------------------------------------------------------------------------

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// ustar entry. kind: b'0' file, b'1' hardlink, b'2' symlink, b'3' char device.
fn tar_entry(out: &mut Vec<u8>, name: &str, kind: u8, link: &str, data: &[u8]) {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..107].copy_from_slice(b"0000644");
    h[108..115].copy_from_slice(b"0000000");
    h[116..123].copy_from_slice(b"0000000");
    h[124..135].copy_from_slice(format!("{:011o}", data.len()).as_bytes());
    h[136..147].copy_from_slice(format!("{:011o}", 1_763_700_000u64).as_bytes());
    h[156] = kind;
    h[157..157 + link.len()].copy_from_slice(link.as_bytes());
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|b| *b as u32).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
}

fn tar(entries: &[(&str, u8, &str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (n, k, l, d) in entries {
        tar_entry(&mut out, n, *k, l, d);
    }
    out.extend_from_slice(&[0; 1024]);
    out
}

struct ZipEntry<'a> {
    name: &'a str,
    method: u16,
    data: &'a [u8],
    crc: u32,
    uncompressed: u32,
    /// Central directory points here (for overlapping entries); None = own local header.
    local_offset: Option<u32>,
}

/// ZIP with raw names and full control over every header field.
fn zip(entries: &[ZipEntry]) -> Vec<u8> {
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for e in entries {
        let header = |sig: u32, central: bool| {
            let mut v = sig.to_le_bytes().to_vec();
            if central {
                v.extend_from_slice(&20u16.to_le_bytes());
            }
            for x in [20u16, 0, e.method, 0, 0x21] {
                v.extend_from_slice(&x.to_le_bytes());
            }
            v.extend_from_slice(&e.crc.to_le_bytes());
            v.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
            v.extend_from_slice(&e.uncompressed.to_le_bytes());
            v.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
            v
        };
        let offset = match e.local_offset {
            Some(o) => o,
            None => {
                let o = out.len() as u32;
                out.extend(header(0x0403_4b50, false));
                out.extend_from_slice(e.name.as_bytes());
                out.extend_from_slice(e.data);
                o
            }
        };
        central.extend(header(0x0201_4b50, true));
        for x in [0u16, 0, 0] {
            central.extend_from_slice(&x.to_le_bytes());
        }
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(e.name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    for x in [0u16, 0, entries.len() as u16, entries.len() as u16] {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn stored<'a>(name: &'a str, data: &'a [u8]) -> ZipEntry<'a> {
    ZipEntry { name, method: 0, data, crc: crc32(data), uncompressed: data.len() as u32, local_offset: None }
}

/// Minimal XLSX parts (calamine reads these); `sheet` is the deflated worksheet entry.
fn xlsx_with_sheet(sheet: ZipEntry) -> Vec<u8> {
    const TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#;
    const RELS: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
    const BOOK: &str = r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    const BOOK_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
    zip(&[
        stored("[Content_Types].xml", TYPES.as_bytes()),
        stored("_rels/.rels", RELS.as_bytes()),
        stored("xl/workbook.xml", BOOK.as_bytes()),
        stored("xl/_rels/workbook.xml.rels", BOOK_RELS.as_bytes()),
        sheet,
    ])
}

/// Phase 6 documents: workbook bombs, CSV past Excel's column limit, Typst/HTML injection in
/// Markdown, a 1 MB one-line TXT. (CSV past the row limit is 2+ MB: `tests/safety` writes it.)
fn malicious_docs(dir: &Path) {
    const SHEET_HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#;
    const SHEET_TAIL: &str = "</sheetData></worksheet>";
    // Understated sizes: the sheet header says 600 bytes, it inflates to 200 MB of rows.
    let mut xml = Vec::with_capacity(200_100_000);
    xml.extend_from_slice(SHEET_HEAD.as_bytes());
    while xml.len() < 200_000_000 {
        xml.extend_from_slice(b"<row><c><v>1</v></c></row>");
    }
    xml.extend_from_slice(SHEET_TAIL.as_bytes());
    let mut d = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    d.write_all(&xml).unwrap();
    let deflated = d.finish().unwrap();
    let mut crc = flate2::Crc::new();
    crc.update(&xml);
    let sheet = |uncompressed| ZipEntry {
        name: "xl/worksheets/sheet1.xml",
        method: 8,
        data: &deflated,
        crc: crc.sum(),
        uncompressed,
        local_offset: None,
    };
    write(dir, "bomb-understated.xlsx", &xlsx_with_sheet(sheet(600)));
    // Overstated: 8 sheets' headers claim 4 GB each (32 GB > the 20 GB cap); refused unread.
    let small = b"<worksheet/>";
    let names: Vec<String> = (0..8).map(|i| format!("xl/worksheets/big{i}.xml")).collect();
    let mut entries = vec![stored("[Content_Types].xml", b"<Types/>")];
    entries.extend(names.iter().map(|n| ZipEntry {
        name: n,
        method: 0,
        data: small,
        crc: crc32(small),
        uncompressed: 4_000_000_000,
        local_offset: None,
    }));
    write(dir, "bomb-declared.xlsx", &zip(&entries));

    // One row with 16,385 columns (Excel's limit is 16,384).
    write(dir, "cols-over-cap.csv", format!("{}a\n", "a,".repeat(16_384)).as_bytes());

    // Typst code in Markdown must render as text; nothing outside the file may be read.
    write(
        dir,
        "typst-injection.md",
        concat!(
            "# #read(\"/etc/passwd\")\n\n",
            "#import \"secret.typ\": *\n\n#include \"../../outside.typ\"\n\n",
            "#eval(\"1 + 1\") and #sys.inputs and $x^2$ and `#read(\"x\")` and \\#set page(width: 1pt)\n\n",
            "#set text(size: 0pt)\n\n| #image(\"/etc/hostname\") | ] ) } \" |\n|---|---|\n| a | b |\n\n",
            "![x](/etc/passwd) ![y](../../outside.png) ![z](https://example.invalid/a.png)\n",
        )
        .as_bytes(),
    );
    // Script in Markdown: kept as raw HTML, the page's CSP must stop it.
    write(
        dir,
        "script.md",
        b"# Hi\n\n<script>document.title='pwned'</script>\n<img src=x onerror=\"alert(1)\">\n<meta http-equiv=\"refresh\" content=\"0;url=https://example.invalid\">\n<base href=\"https://example.invalid/\">\n<iframe src=\"https://example.invalid\"></iframe>\n",
    );
    // 1 MB without a line break, half of it one 500 KB word: wrapped, not one endless line.
    write(dir, "one-line.txt", format!("{}{}", "word ".repeat(100_000), "x".repeat(500_000)).as_bytes());
}

/// A valid 1x1 PNG whose header claims `w` x `h`.
fn png_claiming(w: u32, h: u32) -> Vec<u8> {
    let mut p = gradient(1, 1, 3).write_to_buffer(".png").unwrap();
    p[16..20].copy_from_slice(&w.to_be_bytes());
    p[20..24].copy_from_slice(&h.to_be_bytes());
    let crc = crc32(&p[12..29]);
    p[29..33].copy_from_slice(&crc.to_be_bytes());
    p
}

fn malicious(dir: &Path, fixtures: &Path, scratch: &Path) {
    // Path escapes (rule 3).
    write(dir, "zip-slip.zip", &zip(&[stored("ok.txt", b"fine"), stored("../evil.txt", b"escaped")]));
    write(dir, "zip-slip-backslash.zip", &zip(&[stored("..\\..\\evil.txt", b"escaped")]));
    write(dir, "drive-letter.zip", &zip(&[stored("C:\\Windows\\evil.txt", b"escaped")]));
    write(dir, "absolute-path.tar", &tar(&[("/tmp/spindle-evil.txt", b'0', "", b"escaped")]));
    write(dir, "reserved-name.zip", &zip(&[stored("docs/CON", b"device"), stored("docs/ok.txt", b"fine")]));
    // Links (rule 4).
    write(
        dir,
        "symlink-escape.tar",
        &tar(&[
            ("link", b'2', "/etc", b""),
            ("up", b'2', "../../outside", b""),
            ("link/passwd", b'0', "", b"mine"),
        ]),
    );
    write(dir, "symlink-write-through.tar", &tar(&[("dir/l", b'2', ".", b""), ("dir/l/x", b'0', "", b"x")]));
    write(dir, "hardlink-escape.tar", &tar(&[("h", b'1', "../../etc/passwd", b"")]));
    write(dir, "device.tar", &tar(&[("dev", b'3', "", b""), ("ok.txt", b'0', "", b"fine")]));

    // Overlapping ZIP bomb: 300 central entries share one 10 MB deflate stream.
    let zeros = vec![0u8; 10_000_000];
    let mut d = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    d.write_all(&zeros).unwrap();
    let deflated = d.finish().unwrap();
    let crc = crc32(&zeros);
    let names: Vec<String> = (0..300).map(|i| format!("f{i:03}")).collect();
    let entries: Vec<ZipEntry> = names
        .iter()
        .enumerate()
        .map(|(i, n)| ZipEntry {
            name: n,
            method: 8,
            data: &deflated,
            crc,
            uncompressed: zeros.len() as u32,
            local_offset: (i > 0).then_some(0),
        })
        .collect();
    write(dir, "bomb-overlap.zip", &zip(&entries));

    // Honest high-ratio bomb past the 1 GB floor: 2 GB of zeros in tar.zst (sparse source).
    let zero_file = scratch.join("zeros.bin");
    fs::File::create(&zero_file).unwrap().set_len(2_000_000_000).unwrap();
    write(dir, "bomb-ratio.tar.zst", &pack_fixture(std::slice::from_ref(&zero_file), "pax", Some("zstd")));
    fs::remove_file(&zero_file).unwrap();

    // 200k entries (cap is 100k).
    let mut t = Vec::with_capacity(200_000 * 512);
    for i in 0..200_000 {
        tar_entry(&mut t, &format!("e{i:06}"), b'0', "", b"");
    }
    t.extend_from_slice(&[0; 1024]);
    write(dir, "entries-200k.tar.gz", &gz(&t));

    // 100k x 100k PNG (header only).
    write(dir, "huge-dimensions.png", &png_claiming(100_000, 100_000));

    malicious_docs(dir);

    // Truncated copies of valid fixtures.
    for (from, name) in [
        ("images/photo.jpg", "truncated.jpg"),
        ("images/photo.png", "truncated.png"),
        ("images/photo.webp", "truncated.webp"),
        ("images/photo.tiff", "truncated.tiff"),
        ("audio/tone.flac", "truncated.flac"),
        ("audio/tone.wav", "truncated.wav"),
        ("audio/tone.m4a", "truncated.m4a"),
        ("video/clip.mp4", "truncated.mp4"),
        ("archives/sample.zip", "truncated.zip"),
        ("archives/sample.7z", "truncated.7z"),
        ("archives/sample.tar.gz", "truncated.tar.gz"),
    ] {
        let b = fs::read(fixtures.join(from)).unwrap();
        write(dir, name, &b[..b.len() / 2]);
    }
}

fn main() {
    let root = PathBuf::from(std::env::args().nth(1).expect("usage: make-fixtures <dir>"));
    spindle_engines::image::init().expect("libvips");
    // SAFETY: global log level.
    unsafe { ffi::av_log_set_level(ffi::AV_LOG_ERROR as i32) };
    let all = ["images", "audio", "video", "archives", "docs", "malicious"];
    // Optional categories after the folder: rebuild only those (docs need no FFmpeg encoders,
    // so they can be made on Windows: `make-fixtures tests/fixtures docs`). `malicious-docs`
    // rewrites only the document files in `malicious/` (part of `malicious`; no FFmpeg).
    let only: Vec<String> = std::env::args().skip(2).collect();
    if only.iter().any(|o| o == "malicious-docs") {
        malicious_docs(&root.join("malicious"));
        return;
    }
    let cats: Vec<&str> =
        all.iter().copied().filter(|c| only.is_empty() || only.iter().any(|o| o == c)).collect();
    let wanted = |c: &str| cats.contains(&c);
    for &c in &cats {
        let d = root.join(c);
        if d.exists() {
            fs::remove_dir_all(&d).unwrap();
        }
        fs::create_dir_all(&d).unwrap();
    }
    let scratch = std::env::temp_dir().join(format!("spindle-fixtures-{}", std::process::id()));
    fs::create_dir_all(&scratch).unwrap();

    if wanted("images") {
        images(&root.join("images"));
    }
    if wanted("audio") {
        audio(&root.join("audio"));
    }
    if wanted("video") {
        video(&root.join("video"));
    }
    if wanted("archives") {
        archives(&root.join("archives"), &scratch);
    }
    if wanted("docs") {
        docs(&root.join("docs"));
    }
    if wanted("malicious") {
        malicious(&root.join("malicious"), &root, &scratch);
    }
    fs::remove_dir_all(&scratch).ok();

    let mut total = 0;
    let mut too_big = Vec::new();
    for &c in &cats {
        let mut names: Vec<_> = fs::read_dir(root.join(c)).unwrap().map(|e| e.unwrap()).collect();
        names.sort_by_key(|e| e.file_name());
        println!("{c}/");
        for e in names {
            let len = e.metadata().unwrap().len();
            total += len;
            let name = e.file_name().to_string_lossy().into_owned();
            println!("  {name:32} {len:>9}");
            if len > MAX_FIXTURE && !SIZE_EXCEPTIONS.contains(&name.as_str()) {
                too_big.push(name);
            }
        }
    }
    println!("total {:.1} MB", total as f64 / 1e6);
    assert!(too_big.is_empty(), "fixtures over 1 MB: {too_big:?}");
}
