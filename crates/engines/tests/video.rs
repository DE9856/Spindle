//! Video remux engine. Fixtures are encoded here with the dev FFmpeg (OpenH264, VP9, MPEG-4,
//! AAC, Opus): a moving gradient plus a tone, optionally SRT subtitles. Outputs are verified
//! by re-probing (stream codecs, duration ±0.1 s), never by bytes.

use khepri_core::{ErrorCode, Format, detect};
use khepri_engines::{EngineError, Options, convert};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVPacket};
use rsmpeg::avformat::{AVFormatContextInput, AVFormatContextOutput};
use rsmpeg::avutil::{AVChannelLayout, AVFrame, ra};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use std::ffi::{CStr, CString, OsStr};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

const W: i32 = 160;
const H: i32 = 120;
const FPS: i32 = 25;
const SECONDS: i32 = 2;

struct Spec {
    video: &'static CStr,
    audio: Option<&'static CStr>,
    subtitle: bool,
    muxer: &'static CStr,
}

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

/// Encode a short clip into `muxer` and return its bytes.
fn make(spec: Spec) -> Vec<u8> {
    let file = tempfile::NamedTempFile::new().unwrap();
    let path = CString::new(file.path().to_str().unwrap()).unwrap();
    let mut out = AVFormatContextOutput::builder().format_name(spec.muxer).filename(&path).build().unwrap();
    let global = out.oformat().flags & ffi::AVFMT_GLOBALHEADER as i32 != 0;

    let vcodec = AVCodec::find_encoder_by_name(spec.video).expect("video encoder");
    let mut venc = AVCodecContext::new(&vcodec);
    venc.set_width(W);
    venc.set_height(H);
    venc.set_pix_fmt(ffi::AV_PIX_FMT_YUV420P);
    venc.set_time_base(ra(1, FPS));
    venc.set_framerate(ra(FPS, 1));
    venc.set_gop_size(FPS);
    venc.set_bit_rate(400_000);
    if global {
        venc.set_flags(venc.flags | ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32);
    }
    venc.open(None).unwrap();
    {
        let mut st = out.new_stream();
        st.set_codecpar(venc.extract_codecpar());
        st.set_time_base(venc.time_base);
    }

    let mut aenc = spec.audio.map(|name| {
        let c = AVCodec::find_encoder_by_name(name).expect("audio encoder");
        let mut a = AVCodecContext::new(&c);
        let rate = if name == c"libopus" { 48000 } else { 44100 };
        let fmt = if name == c"libopus" { ffi::AV_SAMPLE_FMT_FLT } else { ffi::AV_SAMPLE_FMT_FLTP };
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
        a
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
    out.write_header(&mut None).unwrap();

    // Video frames: moving gradient.
    for n in 0..FPS * SECONDS {
        let mut f = AVFrame::new();
        f.set_format(ffi::AV_PIX_FMT_YUV420P);
        f.set_width(W);
        f.set_height(H);
        f.alloc_buffer().unwrap();
        // SAFETY: planes allocated for W x H yuv420p with the given linesizes.
        unsafe {
            for (plane, (w, h)) in [(W, H), (W / 2, H / 2), (W / 2, H / 2)].into_iter().enumerate() {
                let base = f.data[plane];
                let ls = f.linesize[plane] as isize;
                for y in 0..h {
                    for x in 0..w {
                        let v = if plane == 0 {
                            (x + y + n * 3) as u8
                        } else {
                            128u8.wrapping_add((n + x) as u8 / 4)
                        };
                        *base.offset(y as isize * ls + x as isize) = v;
                    }
                }
            }
        }
        f.set_pts(n as i64);
        venc.send_frame(Some(&f)).unwrap();
        drain(&mut venc, &mut out, 0);
    }
    venc.send_frame(None).unwrap();
    drain(&mut venc, &mut out, 0);

    // Audio: 440 Hz tone, frame by frame.
    if let Some(a) = aenc.as_mut() {
        let rate = a.sample_rate;
        let frame_size = if a.frame_size > 0 { a.frame_size } else { 1024 };
        let total = (rate * SECONDS) as i64;
        let interleaved = a.sample_fmt == ffi::AV_SAMPLE_FMT_FLT;
        let mut pts = 0i64;
        while pts < total {
            let mut f = AVFrame::new();
            f.set_format(a.sample_fmt);
            f.set_sample_rate(rate);
            f.set_ch_layout(AVChannelLayout::from_nb_channels(2).into_inner());
            f.set_nb_samples(frame_size);
            f.alloc_buffer().unwrap();
            // SAFETY: buffers sized for frame_size float samples x 2 channels.
            unsafe {
                for i in 0..frame_size as usize {
                    let v = ((pts as f64 + i as f64) * 2.0 * std::f64::consts::PI * 440.0 / rate as f64).sin()
                        as f32
                        * 0.3;
                    if interleaved {
                        let p = f.data[0] as *mut f32;
                        *p.add(2 * i) = v;
                        *p.add(2 * i + 1) = v;
                    } else {
                        *(f.data[0] as *mut f32).add(i) = v;
                        *(f.data[1] as *mut f32).add(i) = v;
                    }
                }
            }
            f.set_pts(pts);
            pts += frame_size as i64;
            a.send_frame(Some(&f)).unwrap();
            drain(a, &mut out, 1);
        }
        a.send_frame(None).unwrap();
        drain(a, &mut out, 1);
    }

    if let Some(s) = sub_index {
        for (i, text) in ["Hello", "नमस्ते"].iter().enumerate() {
            let mut p = AVPacket::new();
            // SAFETY: av_new_packet allocates `len` bytes we then fill.
            unsafe {
                ffi::av_new_packet(p.as_mut_ptr(), text.len() as i32);
                std::ptr::copy_nonoverlapping(text.as_ptr(), (*p.as_mut_ptr()).data, text.len());
            }
            p.set_pts(i as i64 * 1000);
            p.set_dts(i as i64 * 1000);
            p.set_duration(900);
            p.set_stream_index(s as i32);
            let tb = out.streams()[s].time_base;
            p.rescale_ts(ra(1, 1000), tb);
            out.interleaved_write_frame(&mut p).unwrap();
        }
    }
    out.write_trailer().unwrap();
    drop(out);
    std::fs::read(file.path()).unwrap()
}

fn run(input: Vec<u8>, name: &str, target: Format) -> Result<(Vec<u8>, String), EngineError> {
    let detected = detect(&input, Some(OsStr::new(name))).expect("input detected");
    let out = tempfile::tempfile().unwrap();
    let mut back = out.try_clone().unwrap();
    let o =
        convert(Box::new(Cursor::new(input)), detected, target, &Options::new(), Box::new(out), &mut |_| {})?;
    let mut bytes = Vec::new();
    back.seek(SeekFrom::Start(0)).unwrap();
    back.read_to_end(&mut bytes).unwrap();
    Ok((bytes, o.method))
}

/// (stream codec names, duration s)
fn probe(bytes: &[u8]) -> (Vec<String>, f64) {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(bytes).unwrap();
    let path = CString::new(f.path().to_str().unwrap()).unwrap();
    let ctx = AVFormatContextInput::open(&path).expect("output opens");
    let codecs = ctx
        .streams()
        .iter()
        .map(|s| {
            unsafe { CStr::from_ptr(ffi::avcodec_get_name(s.codecpar().codec_id)) }
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let d = unsafe { (*ctx.as_ptr()).duration } as f64 / ffi::AV_TIME_BASE as f64;
    (codecs, d)
}

fn h264_aac(muxer: &'static CStr) -> Vec<u8> {
    make(Spec { video: c"libopenh264", audio: Some(c"aac"), subtitle: false, muxer })
}

#[test]
fn h264_aac_remuxes_between_containers() {
    let mkv = h264_aac(c"matroska");
    assert_eq!(detect(&mkv, None).unwrap().format, Format::Mkv);
    for target in [Format::Mp4, Format::Mov] {
        let (out, method) =
            run(mkv.clone(), "clip.mkv", target).unwrap_or_else(|e| panic!("{target:?}: {e}"));
        assert_eq!(method, "remux", "{target:?}");
        assert_eq!(detect(&out, None).unwrap().format, target);
        let (codecs, d) = probe(&out);
        assert_eq!(codecs, ["h264", "aac"], "{target:?}");
        assert!((d - SECONDS as f64).abs() <= 0.1, "{target:?}: {d}");
    }
    let mp4 = h264_aac(c"mp4");
    let (out, method) = run(mp4, "clip.mp4", Format::Mkv).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(probe(&out).0, ["h264", "aac"]);
}

#[test]
fn avi_takes_classic_audio_only() {
    let mkv =
        make(Spec { video: c"libopenh264", audio: Some(c"libmp3lame"), subtitle: false, muxer: c"matroska" });
    let (out, method) = run(mkv, "clip.mkv", Format::Avi).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(detect(&out, None).unwrap().format, Format::Avi);
    let (codecs, d) = probe(&out);
    assert_eq!(codecs, ["h264", "mp3"]);
    assert!((d - SECONDS as f64).abs() <= 0.15, "{d}");

    let e = run(h264_aac(c"matroska"), "clip.mkv", Format::Avi).unwrap_err();
    assert_eq!(e.code, ErrorCode::EngineMissing, "AAC in AVI needs re-encoding: {e}");
}

#[test]
fn webm_takes_vp9_opus_but_not_h264() {
    let mkv =
        make(Spec { video: c"libvpx-vp9", audio: Some(c"libopus"), subtitle: false, muxer: c"matroska" });
    let (out, method) = run(mkv, "v.mkv", Format::WebM).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(detect(&out, None).unwrap().format, Format::WebM);
    assert_eq!(probe(&out).0, ["vp9", "opus"]);

    let e = run(h264_aac(c"mp4"), "clip.mp4", Format::WebM).unwrap_err();
    assert_eq!(e.code, ErrorCode::EngineMissing, "H.264 into WebM needs re-encoding: {e}");
}

#[test]
fn subtitles_the_container_cant_hold_are_dropped() {
    let mkv = make(Spec { video: c"libopenh264", audio: Some(c"aac"), subtitle: true, muxer: c"matroska" });
    assert_eq!(probe(&mkv).0, ["h264", "aac", "subrip"]);
    let (out, method) = run(mkv.clone(), "s.mkv", Format::Mp4).unwrap();
    assert!(method.contains("dropped 1 subtitle"), "{method}");
    assert_eq!(probe(&out).0, ["h264", "aac"]);
    // MOV can't hold SubRip either.
    let (out, _) = run(mkv, "s.mkv", Format::Mov).unwrap();
    assert_eq!(probe(&out).0, ["h264", "aac"]);
}

#[test]
fn video_only_and_audio_only_inputs() {
    let silent = make(Spec { video: c"mpeg4", audio: None, subtitle: false, muxer: c"matroska" });
    let (out, method) = run(silent, "silent.mkv", Format::Mp4).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(probe(&out).0, ["mpeg4"]);

    // Audio-only input -> video target (the matrix never offers this; the engine refuses too).
    let (m4a, _) = run(h264_aac(c"matroska"), "c.mkv", Format::M4a).unwrap();
    assert_eq!(run(m4a, "song.m4a", Format::Mp4).unwrap_err().code, ErrorCode::NoStream);
}

#[test]
fn video_to_audio_extracts_the_track() {
    let (m4a, method) = run(h264_aac(c"mp4"), "clip.mp4", Format::M4a).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(probe(&m4a).0, ["aac"]);
    let (mp3, method) = run(h264_aac(c"matroska"), "clip.mkv", Format::Mp3).unwrap();
    assert_eq!(method, "encode:libmp3lame");
    assert_eq!(probe(&mp3).0, ["mp3"]);
}

#[test]
fn gif_and_corrupt_inputs() {
    let e = run(h264_aac(c"mp4"), "clip.mp4", Format::Gif).unwrap_err();
    assert_eq!(e.code, ErrorCode::EngineMissing);

    let mp4 = h264_aac(c"mp4");
    let e = run(mp4[..mp4.len() / 2].to_vec(), "half.mp4", Format::Mkv).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "moov at the end is gone: {e}");

    let mut junk = vec![0x1A, 0x45, 0xDF, 0xA3];
    junk.extend_from_slice(&[0x33; 2000]);
    let e = run(junk, "junk.mkv", Format::Mp4).unwrap_err();
    assert!(matches!(e.code, ErrorCode::CorruptFile | ErrorCode::NoStream), "{e}");
}
