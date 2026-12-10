//! Video engine (remux + CPU encode), on the committed fixtures (`tests/fixtures/video/`,
//! made by `scripts/make-fixtures`), against the minimal LGPL FFmpeg (OpenH264, SVT-AV1).
//! Outputs are verified by re-probing (codecs, dims, duration ±0.15 s).

use rsmpeg::avformat::AVFormatContextInput;
use rsmpeg::ffi;
use spindle_core::{ErrorCode, Format, detect};
use spindle_engines::{EngineError, Options, convert};
use std::ffi::{CStr, CString, OsStr};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

const SECONDS: f64 = 2.0;

fn fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/video").join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e} (run scripts/make-fixtures)", p.display()))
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
    if unsafe { (*ctx.as_ptr()).nb_streams } == 0 {
        return (Vec::new(), 0.0);
    }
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

fn close(d: f64) -> bool {
    (d - SECONDS).abs() <= 0.15
}

#[test]
fn h264_aac_remuxes_between_containers() {
    let mkv = fixture("clip.mkv");
    assert_eq!(detect(&mkv, None).unwrap().format, Format::Mkv);
    for target in [Format::Mp4, Format::Mov] {
        let (out, method) =
            run(mkv.clone(), "clip.mkv", target).unwrap_or_else(|e| panic!("{target:?}: {e}"));
        assert_eq!(method, "remux", "{target:?}");
        assert_eq!(detect(&out, None).unwrap().format, target);
        let (codecs, d) = probe(&out);
        assert_eq!(codecs, ["h264", "aac"], "{target:?}");
        assert!(close(d), "{target:?}: {d}");
    }
    let (out, method) = run(fixture("clip.mp4"), "clip.mp4", Format::Mkv).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(probe(&out).0, ["h264", "aac"]);
}

#[test]
fn avi_takes_classic_audio_only() {
    let (out, method) = run(fixture("h264-mp3.mkv"), "clip.mkv", Format::Avi).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(detect(&out, None).unwrap().format, Format::Avi);
    let (codecs, d) = probe(&out);
    assert_eq!(codecs, ["h264", "mp3"]);
    assert!(close(d), "{d}");

    // AAC in AVI: video copied, audio re-encoded to MP3.
    let (out, method) = run(fixture("clip.mkv"), "clip.mkv", Format::Avi).unwrap();
    assert_eq!(method, "encode (video: copy, audio: libmp3lame)");
    let (codecs, d) = probe(&out);
    assert_eq!(codecs, ["h264", "mp3"]);
    assert!(close(d), "{d}");
}

#[test]
fn webm_takes_vp9_opus_and_encodes_the_rest_to_av1_opus() {
    let (out, method) = run(fixture("clip.webm"), "v.webm", Format::Mkv).unwrap();
    assert_eq!(method, "remux");
    let (out, method) = run(out, "v.mkv", Format::WebM).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(detect(&out, None).unwrap().format, Format::WebM);
    assert_eq!(probe(&out).0, ["vp9", "opus"]);

    let (out, method) = run(fixture("clip.mp4"), "clip.mp4", Format::WebM).unwrap();
    assert_eq!(method, "encode (video: libsvtav1, audio: libopus)");
    assert_eq!(detect(&out, None).unwrap().format, Format::WebM);
    let (codecs, d) = probe(&out);
    assert_eq!(codecs, ["av1", "opus"]);
    assert!(close(d), "{d}");
}

/// (width, height) of the first video stream.
fn dims(bytes: &[u8]) -> (i32, i32) {
    let mut f = tempfile::NamedTempFile::new().unwrap();
    f.write_all(bytes).unwrap();
    let path = CString::new(f.path().to_str().unwrap()).unwrap();
    let ctx = AVFormatContextInput::open(&path).expect("output opens");
    let st = ctx.streams().iter().find(|s| s.codecpar().codec_type == ffi::AVMEDIA_TYPE_VIDEO).unwrap();
    (st.codecpar().width, st.codecpar().height)
}

#[test]
fn codecs_the_container_cant_take_are_encoded_to_h264() {
    // WMV (wmv2 + wmav2 -> both encoded), FLV (flv1 + mp3 -> video encoded, audio copied;
    // FLV stores audio first): no MP4 remux for these videos.
    for (file, mut want) in [("clip.wmv", vec!["h264", "aac"]), ("clip.flv", vec!["h264", "mp3"])] {
        let src = fixture(file);
        let (out, method) = run(src.clone(), file, Format::Mp4).unwrap_or_else(|e| panic!("{file}: {e}"));
        assert!(method.contains("video: libopenh264"), "{file}: {method}");
        assert_eq!(detect(&out, None).unwrap().format, Format::Mp4);
        let (mut codecs, d) = probe(&out);
        codecs.sort();
        want.sort();
        assert_eq!(codecs, want, "{file}");
        assert!(close(d), "{file}: {d}");
        assert_eq!(dims(&out), dims(&src), "{file}");
    }
    // MOV and MKV targets too (AVI takes WMV2 as is; AVI encodes run in tests/conversions).
    for target in [Format::Mov, Format::Mkv] {
        let (out, method) = run(fixture("clip.wmv"), "clip.wmv", target).unwrap();
        assert!(method.contains("libopenh264"), "{target:?}: {method}");
        assert_eq!(detect(&out, None).unwrap().format, target);
        assert_eq!(probe(&out).0[0], "h264", "{target:?}");
        assert!(close(probe(&out).1), "{target:?}");
    }
}

#[test]
fn subtitles_the_container_cant_hold_are_dropped() {
    let mkv = fixture("subtitles.mkv");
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
    let (out, method) = run(fixture("no-audio.mp4"), "silent.mp4", Format::Mkv).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(probe(&out).0, ["h264"]);

    // Audio-only input -> video target (the matrix never offers this; the engine refuses too).
    let (m4a, _) = run(fixture("clip.mkv"), "c.mkv", Format::M4a).unwrap();
    assert_eq!(run(m4a, "song.m4a", Format::Mp4).unwrap_err().code, ErrorCode::NoStream);
    // A video file whose track has no samples.
    assert_eq!(run(fixture("zero-length.mp4"), "z.mp4", Format::Mkv).unwrap_err().code, ErrorCode::NoStream);
}

#[test]
fn video_to_audio_extracts_the_track() {
    let (m4a, method) = run(fixture("clip.mp4"), "clip.mp4", Format::M4a).unwrap();
    assert_eq!(method, "remux");
    assert_eq!(probe(&m4a).0, ["aac"]);
    let (mp3, method) = run(fixture("clip.mkv"), "clip.mkv", Format::Mp3).unwrap();
    assert_eq!(method, "encode:libmp3lame");
    assert_eq!(probe(&mp3).0, ["mp3"]);
}

#[test]
fn corrupt_inputs() {
    let mp4 = fixture("clip.mp4");
    let e = run(mp4[..mp4.len() / 2].to_vec(), "half.mp4", Format::Mkv).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "moov at the end is gone: {e}");

    let mut junk = vec![0x1A, 0x45, 0xDF, 0xA3];
    junk.extend_from_slice(&[0x33; 2000]);
    let e = run(junk, "junk.mkv", Format::Mp4).unwrap_err();
    assert!(matches!(e.code, ErrorCode::CorruptFile | ErrorCode::NoStream), "{e}");
}

fn image_fixture(name: &str) -> Vec<u8> {
    let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/images").join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e} (run scripts/make-fixtures)", p.display()))
}

#[test]
fn video_to_gif_is_animated_480_wide_at_most() {
    let src = fixture("clip.mp4");
    let (gif, method) = run(src.clone(), "clip.mp4", Format::Gif).unwrap();
    assert!(method.starts_with("encode (gif:") && method.contains("12 fps"), "{method}");
    let d = detect(&gif, None).unwrap();
    assert_eq!((d.format, d.animated), (Format::Gif, true));
    let (w, h) = dims(&gif);
    let (sw, sh) = dims(&src);
    assert!(w == sw.min(480), "{w} vs source {sw}");
    // Aspect kept (±1 px rounding).
    assert!((h as f64 - sh as f64 * w as f64 / sw as f64).abs() <= 1.0, "{w}x{h} from {sw}x{sh}");
}

#[test]
fn animated_images_become_video() {
    for file in ["animated.gif", "animated.webp"] {
        let src = image_fixture(file);
        for (target, codec) in [(Format::Mp4, "h264"), (Format::WebM, "av1"), (Format::Mkv, "h264")] {
            let (out, method) =
                run(src.clone(), file, target).unwrap_or_else(|e| panic!("{file} -> {target:?}: {e}"));
            assert!(method.contains("frames"), "{method}");
            assert_eq!(detect(&out, None).unwrap().format, target, "{file}");
            let (codecs, d) = probe(&out);
            assert_eq!(codecs, [codec], "{file} -> {target:?}");
            assert!(d > 0.0, "{file} -> {target:?}: duration {d}");
            let (w, h) = dims(&out);
            assert!(w % 2 == 0 && h % 2 == 0 && w > 0, "{w}x{h}");
        }
    }
}

fn plan(name: &str, target: Format) -> spindle_engines::video::Plan {
    let input = fixture(name);
    let len = input.len() as u64;
    let detected = detect(&input, Some(OsStr::new(name))).expect("input detected");
    spindle_engines::video::plan_conversion(
        Box::new(Cursor::new(input)),
        detected,
        target,
        &Options::new(),
        len,
    )
    .unwrap()
}

/// The helper queues by this plan (phase 3 step 7), so it must agree with what `convert`
/// then does: same remux/encode decision, the length, a plausible output size.
#[test]
fn plan_matches_what_convert_does() {
    for (name, target, encode) in [
        ("clip.mkv", Format::Mp4, false),  // H.264 + AAC fit MP4
        ("clip.webm", Format::Mp4, false), // MP4 takes VP9 + Opus
        ("clip.webm", Format::Mov, true),  // MOV can't hold VP9
        ("clip.mp4", Format::WebM, true),  // WebM: H.264 -> AV1
        ("clip.wmv", Format::Avi, false),  // WMV2 copies into AVI; only audio is encoded
        ("clip.mkv", Format::Gif, true),
    ] {
        let p = plan(name, target);
        assert_eq!(p.encode_video, encode, "{name} -> {target:?}: {p:?}");
        let d = p.duration_s.expect("duration known");
        assert!(close(d), "{name}: {d}");
        let len = fixture(name).len() as u64;
        assert!(p.out_bytes > 0 && p.out_bytes < len * 40, "{name} -> {target:?}: {p:?} (input {len})");
        if !encode && target != Format::Gif {
            assert_eq!(p.out_bytes, len + len / 10, "remux: input + 10%");
        }
        let (_, method) = run(fixture(name), name, target).unwrap();
        let encoded = method.contains("video: ") && !method.contains("video: copy") || target == Format::Gif;
        assert_eq!(encoded, encode, "{name} -> {target:?}: plan {p:?}, convert said {method}");
    }
    let audio = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/audio/tone.mp3"),
    )
    .unwrap();
    let detected = detect(&audio, None).unwrap();
    let e = spindle_engines::video::plan_conversion(
        Box::new(Cursor::new(audio)),
        detected,
        Format::Mp4,
        &Options::new(),
        1,
    )
    .unwrap_err();
    assert_eq!(e.code, ErrorCode::NoStream);
}
