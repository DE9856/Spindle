//! Video conversion, phase 1: **remux only** (stream copy into another container).
//!
//! Every video and audio stream must be accepted by the target container as is; otherwise
//! the job needs re-encoding, which arrives with the GPU/OpenH264/SVT-AV1 encoders (phase 3)
//! and is reported as `engine_missing`. Subtitles, attachments and cover images are copied
//! when the container takes them and dropped otherwise (reported in `method`).

use crate::ff::{demuxer, err, init, input_io, open_output, require_streams};
use crate::{EngineError, Input, Options, Outcome, Output, Progress};
use khepri_core::{Detected, ErrorCode, Format};
use rsmpeg::avcodec::{AVBSFContext, AVBSFContextUninit, AVBitStreamFilter, AVPacket};
use rsmpeg::avformat::{AVFormatContextInput, AVIOContextContainer, AVInputFormat};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use std::ffi::CStr;

fn muxer(f: Format) -> Option<&'static CStr> {
    Some(match f {
        Format::Mp4 => c"mp4",
        Format::Mkv => c"matroska",
        Format::Mov => c"mov",
        Format::WebM => c"webm",
        Format::Avi => c"avi",
        _ => return None,
    })
}

fn mktag(t: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*t)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Video,
    Audio,
    Subtitle,
    /// Attachments (fonts), data, cover images.
    Extra,
}

struct Plan {
    /// input stream index -> output stream index
    map: Vec<Option<usize>>,
    dropped: Vec<&'static str>,
    main_video: usize,
}

fn codec_name(id: ffi::AVCodecID) -> String {
    // SAFETY: returns a static string for any id.
    unsafe { CStr::from_ptr(ffi::avcodec_get_name(id)) }.to_string_lossy().into_owned()
}

/// Decide which streams to copy. Errors if video/audio would need re-encoding.
fn plan(
    input: &AVFormatContextInput,
    oformat: *const ffi::AVOutputFormat,
    avi: bool,
) -> Result<Plan, EngineError> {
    let mut map = vec![None; input.streams().len()];
    let mut dropped = Vec::new();
    let mut next = 0;
    let mut main_video = None;
    for (i, st) in input.streams().iter().enumerate() {
        let par = st.codecpar();
        let attached_pic = st.disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32 != 0;
        let kind = match par.codec_type {
            ffi::AVMEDIA_TYPE_VIDEO if !attached_pic => Kind::Video,
            ffi::AVMEDIA_TYPE_AUDIO => Kind::Audio,
            ffi::AVMEDIA_TYPE_SUBTITLE => Kind::Subtitle,
            _ => Kind::Extra,
        };
        // SAFETY: valid output format and codec id.
        let mut ok =
            unsafe { ffi::avformat_query_codec(oformat, par.codec_id, ffi::FF_COMPLIANCE_NORMAL as i32) }
                == 1;
        // AVI can technically carry AAC/Opus, but most players can't play that: only the
        // classic AVI audio codecs count as copyable (others need re-encoding, phase 3).
        if avi && kind == Kind::Audio {
            ok &= matches!(
                par.codec_id,
                ffi::AV_CODEC_ID_MP3
                    | ffi::AV_CODEC_ID_MP2
                    | ffi::AV_CODEC_ID_AC3
                    | ffi::AV_CODEC_ID_PCM_S16LE
            );
        }
        match (kind, ok) {
            (_, true) => {
                if kind == Kind::Video && main_video.is_none() {
                    main_video = Some(i);
                }
                map[i] = Some(next);
                next += 1;
            }
            (Kind::Video | Kind::Audio, false) => {
                let what = if kind == Kind::Video { "video" } else { "audio" };
                return Err(EngineError::new(
                    ErrorCode::EngineMissing,
                    format!(
                        "{what} codec {} needs re-encoding for this container (encoders arrive in phase 3)",
                        codec_name(par.codec_id)
                    ),
                ));
            }
            (Kind::Subtitle, false) => dropped.push("subtitle"),
            (Kind::Extra, false) => dropped.push("extra"),
        }
    }
    let main_video = main_video.ok_or_else(|| EngineError::new(ErrorCode::NoStream, "no video stream"))?;
    Ok(Plan { map, dropped, main_video })
}

pub fn convert(
    input: Box<dyn Input>,
    detected: Detected,
    target: Format,
    _options: &Options,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    use khepri_core::Category;
    match detected.format.category() {
        Category::Video if target != Format::Gif => {}
        Category::Audio => return Err(EngineError::new(ErrorCode::NoStream, "audio file has no video")),
        _ => {
            return Err(EngineError::new(
                ErrorCode::EngineMissing,
                "GIF and animated-image conversion arrive with the encoders (phase 3)",
            ));
        }
    }
    init();
    let mux = muxer(target).ok_or_else(|| {
        EngineError::new(ErrorCode::UnsupportedFormat, format!("{target:?} is not a video target"))
    })?;
    let dmx = demuxer(detected.format).ok_or_else(|| {
        EngineError::new(ErrorCode::UnsupportedFormat, format!("no demuxer for {:?}", detected.format))
    })?;
    let fmt = AVInputFormat::find(dmx)
        .ok_or_else(|| EngineError::new(ErrorCode::EngineMissing, "demuxer missing"))?;
    let mut input = AVFormatContextInput::builder()
        .format(&fmt)
        .io_context(AVIOContextContainer::Custom(input_io(input)?))
        .open()
        .map_err(err(ErrorCode::CorruptFile, "open"))?;

    require_streams(&input)?;
    // Never write a file we can't describe: if FFmpeg couldn't learn a video stream's size or
    // pixel format (no decoder for it), MP4/MOV headers would come out broken.
    for st in input.streams() {
        let par = st.codecpar();
        let attached = st.disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32 != 0;
        if par.codec_type == ffi::AVMEDIA_TYPE_VIDEO
            && !attached
            && (par.width <= 0 || par.height <= 0 || par.format < 0)
        {
            return Err(EngineError::new(
                ErrorCode::EngineMissing,
                format!(
                    "can't read the parameters of the {} video stream (decoder missing)",
                    codec_name(par.codec_id)
                ),
            ));
        }
    }
    let (mut out, write_errors) = open_output(mux, output)?;
    let plan = plan(&input, out.oformat().as_ptr(), target == Format::Avi)?;
    let hevc_tag = matches!(target, Format::Mp4 | Format::Mov);
    let mut bsfs: Vec<Option<AVBSFContext>> = (0..input.streams().len()).map(|_| None).collect();
    for (i, st) in input.streams().iter().enumerate() {
        if plan.map[i].is_none() {
            continue;
        }
        let mut par = st.codecpar().clone();
        let codec_id = par.codec_id;
        // AVI needs H.264/HEVC with start codes (Annex B); MP4/MKV store them length-prefixed
        // (extradata starts with 1), and the AVI muxer does not convert on its own.
        if target == Format::Avi && matches!(codec_id, ffi::AV_CODEC_ID_H264 | ffi::AV_CODEC_ID_HEVC) {
            // SAFETY: extradata is `extradata_size` bytes when non-null.
            let length_prefixed =
                unsafe { !par.extradata.is_null() && par.extradata_size > 0 && *par.extradata == 1 };
            if length_prefixed {
                let name =
                    if codec_id == ffi::AV_CODEC_ID_H264 { c"h264_mp4toannexb" } else { c"hevc_mp4toannexb" };
                let filter = AVBitStreamFilter::find_by_name(name).ok_or_else(|| {
                    EngineError::new(ErrorCode::EngineMissing, format!("FFmpeg without {name:?}"))
                })?;
                let mut b = AVBSFContextUninit::new(&filter);
                b.set_par_in(&par);
                b.set_time_base_in(st.time_base);
                let b = b.init().map_err(err(ErrorCode::CorruptFile, "bitstream filter"))?;
                par = b.par_out().clone();
                bsfs[i] = Some(b);
            }
        }
        let tb = st.time_base;
        let disposition = st.disposition;
        let mut o = out.new_stream();
        o.set_codecpar(par);
        o.set_time_base(tb);
        o.set_disposition(disposition);
        // SAFETY: plain fields on live streams; metadata copy allocates as needed.
        unsafe {
            let p = o.codecpar_mut().as_mut_ptr();
            // A tag from the source container may not fit; let the muxer pick, except
            // HEVC, which Apple players only accept as 'hvc1'.
            (*p).codec_tag = if hevc_tag && codec_id == ffi::AV_CODEC_ID_HEVC { mktag(b"hvc1") } else { 0 };
            ffi::av_dict_copy(&mut (*o.as_mut_ptr()).metadata, (*st.as_ptr()).metadata, 0);
        }
    }
    // SAFETY: both contexts open.
    unsafe { ffi::av_dict_copy(&mut (*out.as_mut_ptr()).metadata, (*input.as_ptr()).metadata, 0) };

    let write = |what: &'static str, w: &crate::WriteErrors| {
        let w = w.clone();
        move |e: RsmpegError| EngineError::new(w.code_or(ErrorCode::IoError), format!("{what}: {e}"))
    };
    // FFmpeg's query can say yes and the muxer still refuse at the header (e.g. Opus in MOV
    // is "experimental"). Without a write error that means: needs re-encoding.
    out.write_header(&mut None).map_err(|e| {
        let code = write_errors.code_or(ErrorCode::EngineMissing);
        EngineError::new(code, format!("container refused these streams (needs re-encoding, phase 3): {e}"))
    })?;

    let in_tbs: Vec<ffi::AVRational> = input.streams().iter().map(|s| s.time_base).collect();
    let out_tbs: Vec<ffi::AVRational> = out.streams().iter().map(|s| s.time_base).collect();
    // SAFETY: plain field read.
    let duration = unsafe { (*input.as_ptr()).duration };
    let total_s = if duration > 0 { duration as f64 / ffi::AV_TIME_BASE as f64 } else { 0.0 };
    let mut last = 0.0f32;
    while let Some(mut pkt) = input.read_packet().map_err(err(ErrorCode::CorruptFile, "read"))? {
        let i = pkt.stream_index as usize;
        let Some(o) = plan.map.get(i).copied().flatten() else { continue };
        if i == plan.main_video && total_s > 0.0 && pkt.dts != ffi::AV_NOPTS_VALUE {
            let t = pkt.dts as f64 * in_tbs[i].num as f64 / in_tbs[i].den as f64;
            let p = ((t / total_s) * 100.0).clamp(0.0, 99.0) as f32;
            if p - last >= 1.0 {
                last = p;
                progress.percent(p);
            }
        }
        let mut write_one = |pkt: &mut AVPacket| {
            pkt.rescale_ts(in_tbs[i], out_tbs[o]);
            pkt.set_stream_index(o as i32);
            pkt.set_pos(-1);
            out.interleaved_write_frame(pkt).map_err(|e| {
                let codec = codec_name(input.streams()[i].codecpar().codec_id);
                EngineError::new(
                    write_errors.code_or(ErrorCode::IoError),
                    format!("write {codec} packet: {e}"),
                )
            })
        };
        match bsfs[i].as_mut() {
            None => write_one(&mut pkt)?,
            Some(b) => {
                b.send_packet(Some(&mut pkt)).map_err(err(ErrorCode::CorruptFile, "bitstream filter"))?;
                // Filtered output comes back in the same packet (an FFmpeg/rsmpeg rule).
                // mp4toannexb never holds packets back, so no flush is needed at the end.
                loop {
                    match b.receive_packet(&mut pkt) {
                        Ok(()) => write_one(&mut pkt)?,
                        Err(RsmpegError::BitstreamDrainError | RsmpegError::BitstreamFlushedError) => break,
                        Err(e) => {
                            return Err(EngineError::new(
                                ErrorCode::CorruptFile,
                                format!("bitstream filter: {e}"),
                            ));
                        }
                    }
                }
            }
        }
    }
    out.write_trailer().map_err(write("write trailer", &write_errors))?;
    progress.percent(100.0);
    let method = if plan.dropped.is_empty() {
        "remux".to_owned()
    } else {
        let subs = plan.dropped.iter().filter(|d| **d == "subtitle").count();
        let extra = plan.dropped.len() - subs;
        let mut parts = Vec::new();
        if subs > 0 {
            parts.push(format!("{subs} subtitle"));
        }
        if extra > 0 {
            parts.push(format!("{extra} other"));
        }
        format!("remux (dropped {} stream(s) the container can't hold)", parts.join(", "))
    };
    Ok(Outcome { method })
}
