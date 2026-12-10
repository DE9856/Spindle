//! Audio engine: inputs generated in code (WAV writer below), outputs verified by re-probing
//! with FFmpeg (codec, rate, channels, duration ±0.1 s, bit depth, tags). Never byte equality.

use rsmpeg::avformat::{AVFormatContextInput, AVFormatContextOutput};
use rsmpeg::ffi;
use spindle_core::{ErrorCode, Format, detect};
use spindle_engines::{EngineError, Options, convert};
use std::ffi::{CStr, CString, OsStr};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

// ---------------------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------------------

struct Wav {
    rate: u32,
    channels: u16,
    bits: u16,
    seconds: f64,
    title: Option<&'static str>,
}

impl Default for Wav {
    fn default() -> Self {
        Wav { rate: 44100, channels: 2, bits: 16, seconds: 2.0, title: None }
    }
}

/// PCM WAV with a 440 Hz tone (a different tone per channel), optional INFO title.
fn wav(w: Wav) -> Vec<u8> {
    let frames = (w.rate as f64 * w.seconds) as usize;
    let bytes_per = (w.bits / 8) as usize;
    let mut data = Vec::with_capacity(frames * w.channels as usize * bytes_per);
    for i in 0..frames {
        for c in 0..w.channels {
            let f = 440.0 * (1.0 + c as f64 * 0.25);
            let v = (2.0 * std::f64::consts::PI * f * i as f64 / w.rate as f64).sin() * 0.5;
            let s = (v * ((1i64 << (w.bits - 1)) - 1) as f64) as i32;
            data.extend_from_slice(&s.to_le_bytes()[..bytes_per]);
        }
    }
    let mut info = Vec::new();
    if let Some(t) = w.title {
        let mut s = t.as_bytes().to_vec();
        s.push(0);
        if s.len() % 2 == 1 {
            s.push(0);
        }
        info.extend_from_slice(b"INFOINAM");
        info.extend_from_slice(&(t.len() as u32 + 1).to_le_bytes());
        info.extend_from_slice(&s);
    }
    let mut out = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&w.channels.to_le_bytes());
    out.extend_from_slice(&w.rate.to_le_bytes());
    out.extend_from_slice(&(w.rate * w.channels as u32 * bytes_per as u32).to_le_bytes());
    out.extend_from_slice(&(w.channels * bytes_per as u16).to_le_bytes());
    out.extend_from_slice(&w.bits.to_le_bytes());
    if !info.is_empty() {
        out.extend_from_slice(b"LIST");
        out.extend_from_slice(&(info.len() as u32).to_le_bytes());
        out.extend_from_slice(&info);
    }
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&data);
    let riff = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff.to_le_bytes());
    out
}

fn run(input: Vec<u8>, name: &str, target: Format) -> Result<(Vec<u8>, String), EngineError> {
    let detected = detect(&input, Some(OsStr::new(name))).expect("input detected");
    let out = tempfile::tempfile().unwrap();
    let mut back = out.try_clone().unwrap();
    let outcome =
        convert(Box::new(Cursor::new(input)), detected, target, &Options::new(), Box::new(out), &mut |_| {})?;
    let mut bytes = Vec::new();
    back.seek(SeekFrom::Start(0)).unwrap();
    back.read_to_end(&mut bytes).unwrap();
    Ok((bytes, outcome.method))
}

// ---------------------------------------------------------------------------------------
// Probing outputs
// ---------------------------------------------------------------------------------------

#[derive(Debug)]
struct Probe {
    codec: String,
    rate: i32,
    channels: i32,
    seconds: f64,
    bits: i32,
    title: Option<String>,
}

fn tag(dict: *mut ffi::AVDictionary, key: &CStr) -> Option<String> {
    // SAFETY: av_dict_get on a valid (or NULL) dictionary.
    unsafe {
        let e = ffi::av_dict_get(dict, key.as_ptr(), std::ptr::null(), 0);
        (!e.is_null()).then(|| CStr::from_ptr((*e).value).to_string_lossy().into_owned())
    }
}

fn probe(bytes: &[u8]) -> Probe {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(bytes).unwrap();
    let path = CString::new(f.path().to_str().unwrap()).unwrap();
    let ctx = AVFormatContextInput::open(&path).expect("output opens");
    let (index, _) = ctx.find_best_stream(ffi::AVMEDIA_TYPE_AUDIO).unwrap().expect("audio stream");
    let st = &ctx.streams()[index];
    let par = st.codecpar();
    // SAFETY: plain reads from open contexts.
    let (codec, seconds, title) = unsafe {
        let name = CStr::from_ptr(ffi::avcodec_get_name(par.codec_id)).to_string_lossy().into_owned();
        let d = (*ctx.as_ptr()).duration as f64 / ffi::AV_TIME_BASE as f64;
        let st_ptr = *(*ctx.as_ptr()).streams.add(index);
        let title = tag((*ctx.as_ptr()).metadata, c"title").or_else(|| tag((*st_ptr).metadata, c"title"));
        (name, d, title)
    };
    Probe {
        codec,
        rate: par.sample_rate,
        channels: par.ch_layout.nb_channels,
        seconds,
        bits: par.bits_per_raw_sample.max(par.bits_per_coded_sample),
        title,
    }
}

/// Re-wrap the first audio stream of `bytes` into another container (stream copy).
fn rewrap(bytes: &[u8], muxer: &CStr) -> Vec<u8> {
    let mut src_file = tempfile::NamedTempFile::new().unwrap();
    src_file.write_all(bytes).unwrap();
    let dst = tempfile::NamedTempFile::new().unwrap();
    let src_path = CString::new(src_file.path().to_str().unwrap()).unwrap();
    let dst_path = CString::new(dst.path().to_str().unwrap()).unwrap();
    let mut input = AVFormatContextInput::open(&src_path).unwrap();
    let (index, _) = input.find_best_stream(ffi::AVMEDIA_TYPE_AUDIO).unwrap().unwrap();
    let tb = input.streams()[index].time_base;
    let mut out = AVFormatContextOutput::builder().format_name(muxer).filename(&dst_path).build().unwrap();
    {
        let mut st = out.new_stream();
        st.set_codecpar(input.streams()[index].codecpar().clone());
        st.set_time_base(tb);
        unsafe { (*st.codecpar_mut().as_mut_ptr()).codec_tag = 0 };
    }
    out.write_header(&mut None).unwrap();
    let otb = out.streams()[0].time_base;
    while let Some(mut p) = input.read_packet().unwrap() {
        if p.stream_index as usize == index {
            p.rescale_ts(tb, otb);
            p.set_stream_index(0);
            out.interleaved_write_frame(&mut p).unwrap();
        }
    }
    out.write_trailer().unwrap();
    drop(out);
    std::fs::read(dst.path()).unwrap()
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 0.1
}

// ---------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------

#[test]
fn wav_to_every_audio_target() {
    let input = wav(Wav::default());
    for (target, codec, rate, method) in [
        (Format::Mp3, "mp3", 44100, "encode:libmp3lame"),
        (Format::M4a, "aac", 44100, "encode:aac"),
        (Format::Opus, "opus", 48000, "encode:libopus"),
        (Format::Ogg, "vorbis", 44100, "encode:libvorbis"),
        (Format::Flac, "flac", 44100, "encode:flac"),
    ] {
        let (out, m) = run(input.clone(), "tone.wav", target).unwrap_or_else(|e| panic!("{target:?}: {e}"));
        assert_eq!(m, method, "{target:?}: LGPL encoder chosen by name");
        assert_eq!(detect(&out, None).map(|d| d.format), Some(target), "{target:?} output detected");
        let p = probe(&out);
        assert_eq!((p.codec.as_str(), p.rate, p.channels), (codec, rate, 2), "{target:?}: {p:?}");
        assert!(close(p.seconds, 2.0), "{target:?}: duration {p:?}");
    }
}

#[test]
fn flac_back_to_wav_and_mp3_to_m4a() {
    let (flac, _) = run(wav(Wav::default()), "t.wav", Format::Flac).unwrap();
    let (wav_out, m) = run(flac, "t.flac", Format::Wav).unwrap();
    assert_eq!(m, "encode:pcm_s16le");
    let p = probe(&wav_out);
    assert_eq!((p.codec.as_str(), p.channels), ("pcm_s16le", 2));
    assert!(close(p.seconds, 2.0));

    let (mp3, _) = run(wav(Wav::default()), "t.wav", Format::Mp3).unwrap();
    let (m4a, m) = run(mp3, "t.mp3", Format::M4a).unwrap();
    assert_eq!(m, "encode:aac");
    assert!(close(probe(&m4a).seconds, 2.0));
}

#[test]
fn tags_are_copied() {
    let input = wav(Wav { title: Some("नमस्ते Song"), ..Wav::default() });
    for target in [Format::Mp3, Format::Flac, Format::Opus, Format::M4a, Format::Ogg] {
        let (out, _) = run(input.clone(), "t.wav", target).unwrap();
        assert_eq!(probe(&out).title.as_deref(), Some("नमस्ते Song"), "{target:?}");
    }
}

#[test]
fn hi_res_stays_24_bit_in_lossless_targets() {
    let input = wav(Wav { bits: 24, ..Wav::default() });
    let (flac, _) = run(input, "hi.wav", Format::Flac).unwrap();
    assert_eq!(probe(&flac).bits, 24);
    let (back, m) = run(flac, "hi.flac", Format::Wav).unwrap();
    assert_eq!(m, "encode:pcm_s24le");
    assert_eq!(probe(&back).codec, "pcm_s24le");
}

#[test]
fn channels_and_rates_fit_the_target() {
    // 5.1 with an unspecified layout (plain WAV header).
    let surround = wav(Wav { channels: 6, seconds: 1.0, ..Wav::default() });
    let (mp3, _) = run(surround.clone(), "s.wav", Format::Mp3).unwrap();
    assert_eq!(probe(&mp3).channels, 2, "MP3 downmixed to stereo");
    let (m4a, _) = run(surround, "s.wav", Format::M4a).unwrap();
    assert_eq!(probe(&m4a).channels, 6, "AAC keeps 5.1");

    let hi_rate = wav(Wav { rate: 96000, seconds: 1.0, ..Wav::default() });
    let (mp3, _) = run(hi_rate.clone(), "r.wav", Format::Mp3).unwrap();
    assert_eq!(probe(&mp3).rate, 48000, "closest MP3 rate");
    let (flac, _) = run(hi_rate, "r.wav", Format::Flac).unwrap();
    assert_eq!(probe(&flac).rate, 96000, "FLAC keeps the rate");

    let mono = wav(Wav { channels: 1, rate: 22050, seconds: 1.0, ..Wav::default() });
    let (opus, _) = run(mono, "m.wav", Format::Opus).unwrap();
    let p = probe(&opus);
    assert_eq!((p.channels, p.rate), (1, 48000));
    assert!(close(p.seconds, 1.0), "{p:?}");
}

#[test]
fn remux_when_codec_already_fits() {
    let (flac, _) = run(wav(Wav::default()), "t.wav", Format::Flac).unwrap();
    let mkv = rewrap(&flac, c"matroska");
    assert_eq!(detect(&mkv, None).unwrap().format, Format::Mkv);
    let (out, m) = run(mkv, "video.mkv", Format::Flac).unwrap();
    assert_eq!(m, "remux");
    let p = probe(&out);
    assert_eq!(p.codec, "flac");
    assert!(close(p.seconds, 2.0), "{p:?}");

    let (m4a, _) = run(wav(Wav::default()), "t.wav", Format::M4a).unwrap();
    let mp4 = rewrap(&m4a, c"mp4");
    assert_eq!(detect(&mp4, Some(OsStr::new("clip.mp4"))).unwrap().format, Format::Mp4);
    let (out, m) = run(mp4, "clip.mp4", Format::M4a).unwrap();
    assert_eq!(m, "remux", "AAC from a video into M4A without re-encoding");
    assert!(close(probe(&out).seconds, 2.0));

    let (opus, _) = run(wav(Wav::default()), "t.wav", Format::Opus).unwrap();
    let webm = rewrap(&opus, c"webm");
    let (out, m) = run(webm, "v.webm", Format::Opus).unwrap();
    assert_eq!(m, "remux");
    assert_eq!(probe(&out).codec, "opus");
}

#[test]
fn truncated_and_corrupt_inputs_are_corrupt_file() {
    let (flac, _) = run(wav(Wav::default()), "t.wav", Format::Flac).unwrap();
    let e = run(flac[..flac.len() / 2].to_vec(), "half.flac", Format::Mp3).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "{e}");

    let w = wav(Wav::default());
    let e = run(w[..w.len() / 3].to_vec(), "half.wav", Format::Flac).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "{e}");

    let mut junk = b"ID3\x04\0\0\0\0\0\0".to_vec();
    junk.extend_from_slice(&[0x5A; 4000]);
    let e = run(junk, "junk.mp3", Format::Wav).unwrap_err();
    assert!(matches!(e.code, ErrorCode::CorruptFile | ErrorCode::NoStream), "{e}");

    let e = run(b"fLaC\0\0\0\x22garbage".to_vec(), "junk.flac", Format::Mp3).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "{e}");
}

#[test]
fn reports_ffmpeg_licence() {
    let l = spindle_engines::audio::ffmpeg_license();
    assert!(l.contains("GPL"), "{l}"); // "LGPL version 2.1 or later" or "GPL version 3 or later"
    // CI and release builds set this: the linked FFmpeg must be the LGPL one.
    if std::env::var_os("SPINDLE_REQUIRE_LGPL_FFMPEG").is_some() {
        assert!(l.starts_with("LGPL"), "linked a non-LGPL FFmpeg: {l}");
    }
}
