//! Video conversion: **remux first**, encode only what the target container can't hold.
//!
//! Per input stream:
//! - video/audio the container takes as is -> stream copy (bit-exact, fast);
//! - other video -> decode -> swscale (yuv420p, even size) -> encode: H.264 with OpenH264
//!   (MP4/MKV/MOV/AVI), AV1 with SVT-AV1 preset 8 (WebM). GPU encoders: phase 3 step 6;
//! - other audio -> the audio engine's pipeline: AAC (MP4/MOV/MKV), Opus (WebM), MP3 (AVI);
//! - subtitles, attachments, cover images -> copied when the container takes them, else
//!   dropped (reported in `method`).
//!
//! Encoders are chosen by name only and are all LGPL-compatible (never x264/x265). Rotation
//! (phone clips) is kept as the display-matrix flag, not re-rendered.

use crate::audio;
use crate::ff::{demuxer, err, init, input_io, open_output, require_streams};
use crate::{EngineError, Input, Options, Outcome, Output, Progress, WriteErrors};
use khepri_core::{Detected, ErrorCode, Format};
use rsmpeg::avcodec::{
    AVBSFContext, AVBSFContextUninit, AVBitStreamFilter, AVCodec, AVCodecContext, AVCodecParameters, AVPacket,
};
use rsmpeg::avformat::{AVFormatContextInput, AVFormatContextOutput, AVIOContextContainer, AVInputFormat};
use rsmpeg::avutil::{AVDictionary, AVFrame, ra};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swscale::SwsContext;
use std::ffi::CStr;
use std::io::Cursor;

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

fn codec_name(id: ffi::AVCodecID) -> String {
    // SAFETY: returns a static string for any id.
    unsafe { CStr::from_ptr(ffi::avcodec_get_name(id)) }.to_string_lossy().into_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Video,
    Audio,
    Subtitle,
    /// Attachments (fonts), data, cover images.
    Extra,
}

fn kind(st: &ffi::AVStream) -> Kind {
    // SAFETY: every stream of an open context has codecpar.
    let par = unsafe { &*st.codecpar };
    let attached_pic = st.disposition & ffi::AV_DISPOSITION_ATTACHED_PIC as i32 != 0;
    match par.codec_type {
        ffi::AVMEDIA_TYPE_VIDEO if !attached_pic => Kind::Video,
        ffi::AVMEDIA_TYPE_AUDIO => Kind::Audio,
        ffi::AVMEDIA_TYPE_SUBTITLE => Kind::Subtitle,
        _ => Kind::Extra,
    }
}

// ------------------------------------------------------------------------------------------
// Encoder choices
// ------------------------------------------------------------------------------------------

/// A video encoder and its fast defaults.
struct VideoEnc {
    name: &'static CStr,
    options: &'static [(&'static CStr, &'static CStr)],
    /// Bitrate = width * height * fps * this; 0 = the encoder runs in constant quality.
    bits_per_pixel: f64,
}

/// CPU encoder for a target container.
fn video_encoder(target: Format) -> VideoEnc {
    match target {
        // SVT-AV1 preset 8 (CLAUDE.md), constant quality.
        Format::WebM => VideoEnc {
            name: c"libsvtav1",
            options: &[(c"preset", c"8"), (c"crf", c"35")],
            bits_per_pixel: 0.0,
        },
        // OpenH264: High profile (CABAC), bitrate mode, never drops frames.
        _ => VideoEnc {
            name: c"libopenh264",
            options: &[(c"profile", c"high"), (c"rc_mode", c"bitrate"), (c"allow_skip_frames", c"0")],
            // ~5 Mbps at 1080p30, ~2.2 at 720p30.
            bits_per_pixel: 0.08,
        },
    }
}

/// Audio target for re-encoded tracks in each container.
fn audio_format(target: Format) -> Format {
    match target {
        Format::WebM => Format::Opus,
        Format::Avi => Format::Mp3,
        _ => Format::M4a, // AAC
    }
}

/// Codecs players reliably handle in AVI: anything else is re-encoded to MP3. (The muxer
/// would take AAC/Opus, but most players can't play them from AVI.)
fn avi_audio_ok(id: ffi::AVCodecID) -> bool {
    matches!(
        id,
        ffi::AV_CODEC_ID_MP3 | ffi::AV_CODEC_ID_MP2 | ffi::AV_CODEC_ID_AC3 | ffi::AV_CODEC_ID_PCM_S16LE
    )
}

// ------------------------------------------------------------------------------------------
// Planning: copy or encode, per stream
// ------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Copy,
    Encode,
    Drop,
}

/// Would `mux` accept this stream copied as is? FFmpeg's codec query can say yes and the
/// muxer still refuse at the header (e.g. Opus in MOV is "experimental"), so this also
/// writes a header with just this stream into memory.
fn container_takes(mux: &CStr, st: &ffi::AVStream, target: Format) -> bool {
    // SAFETY: valid stream of an open context.
    let par = unsafe { &*st.codecpar };
    let Ok((mut probe, _)) = open_output(mux, Box::new(Cursor::new(Vec::new()))) else { return false };
    // SAFETY: valid output format and codec id.
    let query = unsafe {
        ffi::avformat_query_codec(probe.oformat().as_ptr(), par.codec_id, ffi::FF_COMPLIANCE_NORMAL as i32)
    };
    if query != 1 {
        return false;
    }
    {
        // SAFETY: `par` is valid; the copy is owned by the new stream.
        let mut copy = AVCodecParameters::new();
        unsafe { ffi::avcodec_parameters_copy(copy.as_mut_ptr(), par) };
        let mut o = probe.new_stream();
        o.set_codecpar(copy);
        o.set_time_base(st.time_base);
        // SAFETY: plain field on a live stream.
        unsafe { (*o.codecpar_mut().as_mut_ptr()).codec_tag = out_tag(target, par.codec_id) };
    }
    probe.write_header(&mut None).is_ok()
}

/// Codec tag for a copied stream: let the muxer pick (a tag from the source container may not
/// fit), except HEVC in MP4/MOV, which Apple players only accept as 'hvc1'.
fn out_tag(target: Format, id: ffi::AVCodecID) -> u32 {
    if matches!(target, Format::Mp4 | Format::Mov) && id == ffi::AV_CODEC_ID_HEVC {
        mktag(b"hvc1")
    } else {
        0
    }
}

fn plan(input: &AVFormatContextInput, mux: &CStr, target: Format) -> Result<Vec<Action>, EngineError> {
    let mut actions = Vec::new();
    let mut any_video = false;
    for st in input.streams().iter() {
        // SAFETY: the wrapper derefs to a valid AVStream.
        let raw: &ffi::AVStream = st;
        let par = st.codecpar();
        let k = kind(raw);
        let mut copy = container_takes(mux, raw, target);
        if k == Kind::Audio && target == Format::Avi {
            copy &= avi_audio_ok(par.codec_id);
        }
        let a = match (k, copy) {
            (_, true) => Action::Copy,
            (Kind::Video | Kind::Audio, false) => Action::Encode,
            (Kind::Subtitle | Kind::Extra, false) => Action::Drop,
        };
        any_video |= k == Kind::Video && a != Action::Drop;
        actions.push(a);
    }
    if !any_video {
        return Err(EngineError::new(ErrorCode::NoStream, "no video stream"));
    }
    Ok(actions)
}

// ------------------------------------------------------------------------------------------
// Video encode lane
// ------------------------------------------------------------------------------------------

struct VideoLane {
    dec: AVCodecContext,
    enc: AVCodecContext,
    sws: Option<SwsContext>,
    out: usize,
    in_tb: ffi::AVRational,
    /// Frame duration in input time base (for frames without a timestamp).
    step: i64,
    last_pts: Option<i64>,
    decoded_any: bool,
}

fn rational_ok(r: ffi::AVRational) -> bool {
    r.num > 0 && r.den > 0
}

/// Bitrate for `enc` at this size and rate, never above the source's own bitrate (re-encoding
/// can't add detail) and never below 300 kbps.
fn pick_bitrate(e: &VideoEnc, w: i32, h: i32, fps: f64, source: i64) -> i64 {
    let by_size = (w as f64 * h as f64 * fps * e.bits_per_pixel) as i64;
    let capped = if source > 0 { by_size.min(source) } else { by_size };
    capped.clamp(300_000, 40_000_000)
}

fn open_video_lane(
    input: &AVFormatContextInput,
    index: usize,
    target: Format,
    global_header: bool,
) -> Result<(VideoLane, AVCodecParameters, &'static CStr), EngineError> {
    let st = &input.streams()[index];
    let par = st.codecpar();
    let dec_codec = AVCodec::find_decoder(par.codec_id).ok_or_else(|| {
        EngineError::new(ErrorCode::EngineMissing, format!("no decoder for {}", codec_name(par.codec_id)))
    })?;
    let mut dec = AVCodecContext::new(&dec_codec);
    dec.apply_codecpar(&par).map_err(err(ErrorCode::CorruptFile, "decoder params"))?;
    dec.set_pkt_timebase(st.time_base);
    // SAFETY: plain fields on an unopened codec context.
    unsafe {
        let c = dec.as_mut_ptr();
        (*c).thread_count = 0; // auto
        (*c).thread_type = (ffi::FF_THREAD_FRAME | ffi::FF_THREAD_SLICE) as i32;
    }
    dec.open(None).map_err(err(ErrorCode::CorruptFile, "open decoder"))?;
    if dec.width <= 0 || dec.height <= 0 {
        return Err(EngineError::new(ErrorCode::CorruptFile, "video stream without a size"));
    }

    // SAFETY: valid context and stream; a NULL frame is allowed.
    let mut fps = unsafe {
        ffi::av_guess_frame_rate(input.as_ptr() as *mut _, st.as_ptr() as *mut _, std::ptr::null_mut())
    };
    if !rational_ok(fps) || fps.num as f64 / fps.den as f64 > 240.0 {
        fps = ra(30, 1);
    }
    let fps_f = fps.num as f64 / fps.den as f64;
    let ve = video_encoder(target);
    let enc_codec = AVCodec::find_encoder_by_name(ve.name).ok_or_else(|| {
        EngineError::new(ErrorCode::EngineMissing, format!("FFmpeg built without the {:?} encoder", ve.name))
    })?;
    let mut enc = AVCodecContext::new(&enc_codec);
    // Even size: 4:2:0 chroma needs it.
    let (w, h) = (dec.width & !1, dec.height & !1);
    if w < 2 || h < 2 {
        return Err(EngineError::new(ErrorCode::CorruptFile, "video is smaller than 2x2"));
    }
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16) as i32;
    // SAFETY: plain fields on an unopened codec context.
    unsafe {
        let c = enc.as_mut_ptr();
        (*c).width = w;
        (*c).height = h;
        (*c).pix_fmt = ffi::AV_PIX_FMT_YUV420P;
        (*c).time_base = st.time_base;
        (*c).framerate = fps;
        (*c).sample_aspect_ratio = dec.sample_aspect_ratio;
        (*c).gop_size = (fps_f * 5.0).round().clamp(1.0, 600.0) as i32;
        (*c).thread_count = threads;
        if ve.bits_per_pixel > 0.0 {
            (*c).bit_rate = pick_bitrate(&ve, w, h, fps_f, par.bit_rate);
        }
        // Output is limited-range YUV; keep the source's colour description when it is YUV.
        (*c).color_range = ffi::AVCOL_RANGE_MPEG;
        let desc = ffi::av_pix_fmt_desc_get(dec.pix_fmt);
        let rgb = !desc.is_null() && (*desc).flags & ffi::AV_PIX_FMT_FLAG_RGB as u64 != 0;
        if !rgb {
            (*c).colorspace = dec.colorspace;
            (*c).color_primaries = dec.color_primaries;
            (*c).color_trc = dec.color_trc;
        }
        if global_header {
            (*c).flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
        }
    }
    let mut opts: Option<AVDictionary> = None;
    for (k, v) in ve.options {
        opts = Some(match opts.take() {
            None => AVDictionary::new(k, v, 0),
            Some(d) => d.set(k, v, 0),
        });
    }
    let unused = enc.open(opts).map_err(err(ErrorCode::EngineMissing, "open video encoder"))?;
    debug_assert!(unused.is_none(), "video encoder ignored options: {:?}", ve.options);

    let mut out_par = enc.extract_codecpar();
    copy_display_matrix(&par, &mut out_par);
    // One frame in input time base (rounded up so timestamps stay increasing).
    // SAFETY: plain rescale between valid rationals.
    let step = unsafe { ffi::av_rescale_q(1, ffi::av_inv_q(fps), st.time_base) }.max(1);
    let lane = VideoLane {
        dec,
        enc,
        sws: None,
        out: 0,
        in_tb: st.time_base,
        step,
        last_pts: None,
        decoded_any: false,
    };
    Ok((lane, out_par, ve.name))
}

/// Keep a phone clip's rotation: the display matrix travels as stream side data.
fn copy_display_matrix(from: &ffi::AVCodecParameters, to: &mut AVCodecParameters) {
    // SAFETY: side-data arrays belong to valid parameter sets; the new entry is allocated by
    // FFmpeg with the source's size and filled by a bounded copy.
    unsafe {
        let sd = ffi::av_packet_side_data_get(
            from.coded_side_data,
            from.nb_coded_side_data,
            ffi::AV_PKT_DATA_DISPLAYMATRIX,
        );
        if sd.is_null() {
            return;
        }
        let p = to.as_mut_ptr();
        let new = ffi::av_packet_side_data_new(
            &mut (*p).coded_side_data,
            &mut (*p).nb_coded_side_data,
            ffi::AV_PKT_DATA_DISPLAYMATRIX,
            (*sd).size,
            0,
        );
        if !new.is_null() {
            std::ptr::copy_nonoverlapping((*sd).data, (*new).data, (*sd).size);
        }
    }
}

impl VideoLane {
    /// Decoded frames -> scale/convert -> encoder -> muxer. Returns the last frame time (s).
    fn drain_decoder(
        &mut self,
        out: &mut AVFormatContextOutput,
        out_tb: ffi::AVRational,
        w: &WriteErrors,
    ) -> Result<Option<f64>, EngineError> {
        let mut at = None;
        loop {
            let frame = match self.dec.receive_frame() {
                Ok(f) => f,
                Err(RsmpegError::DecoderDrainError | RsmpegError::DecoderFlushedError) => return Ok(at),
                // A damaged packet: skip it, as players do. A file with no good frame at all
                // fails at the end (`decoded_any`).
                Err(_) => return Ok(at),
            };
            self.decoded_any = true;
            // Timestamps: best effort, else one frame after the last; never going backwards
            // (encoders and muxers need increasing times).
            let mut pts = frame.best_effort_timestamp;
            if pts == ffi::AV_NOPTS_VALUE {
                pts = self.last_pts.map_or(0, |p| p + self.step);
            }
            if let Some(last) = self.last_pts
                && pts <= last
            {
                continue; // duplicate / out-of-order frame
            }
            self.last_pts = Some(pts);
            at = Some(pts as f64 * self.in_tb.num as f64 / self.in_tb.den as f64);
            let mut f = self.convert(&frame)?;
            f.set_pts(pts);
            // SAFETY: plain field; let the encoder pick frame types.
            unsafe { (*f.as_mut_ptr()).pict_type = ffi::AV_PICTURE_TYPE_NONE };
            self.enc.send_frame(Some(&f)).map_err(err(ErrorCode::IoError, "encode video"))?;
            self.write_packets(out, out_tb, w)?;
        }
    }

    /// The frame in the encoder's pixel format and size (as is when it already matches).
    fn convert(&mut self, frame: &AVFrame) -> Result<AVFrame, EngineError> {
        let (w, h, fmt) = (self.enc.width, self.enc.height, self.enc.pix_fmt);
        if frame.width == w && frame.height == h && frame.format == fmt {
            return Ok(frame.clone());
        }
        let sws = match self.sws.take() {
            None => SwsContext::get_context(
                frame.width,
                frame.height,
                frame.format,
                w,
                h,
                fmt,
                ffi::SWS_BILINEAR,
                None,
                None,
                None,
            ),
            Some(s) => s.get_cached_context(
                frame.width,
                frame.height,
                frame.format,
                w,
                h,
                fmt,
                ffi::SWS_BILINEAR,
                None,
                None,
                None,
            ),
        };
        let mut sws =
            sws.ok_or_else(|| EngineError::new(ErrorCode::CorruptFile, "unsupported pixel format"))?;
        let mut dst = AVFrame::new();
        dst.set_format(fmt);
        dst.set_width(w);
        dst.set_height(h);
        dst.alloc_buffer().map_err(err(ErrorCode::IoError, "frame"))?;
        sws.scale_frame(frame, 0, frame.height, &mut dst).map_err(err(ErrorCode::CorruptFile, "scale"))?;
        self.sws = Some(sws);
        Ok(dst)
    }

    fn write_packets(
        &mut self,
        out: &mut AVFormatContextOutput,
        out_tb: ffi::AVRational,
        w: &WriteErrors,
    ) -> Result<(), EngineError> {
        loop {
            let mut pkt: AVPacket = match self.enc.receive_packet() {
                Ok(p) => p,
                Err(RsmpegError::EncoderDrainError | RsmpegError::EncoderFlushedError) => return Ok(()),
                Err(e) => return Err(EngineError::new(ErrorCode::IoError, format!("encode video: {e}"))),
            };
            pkt.rescale_ts(self.enc.time_base, out_tb);
            pkt.set_stream_index(self.out as i32);
            out.interleaved_write_frame(&mut pkt)
                .map_err(|e| EngineError::new(w.code_or(ErrorCode::IoError), format!("write video: {e}")))?;
        }
    }
}

// ------------------------------------------------------------------------------------------
// Conversion
// ------------------------------------------------------------------------------------------

/// What happens to the packets of one input stream.
enum Lane {
    Skip,
    Copy { out: usize, bsf: Option<AVBSFContext> },
    Video(Box<VideoLane>),
    Audio(Box<audio::Pipeline>),
}

/// AVI needs H.264/HEVC with start codes (Annex B); MP4/MKV store them length-prefixed
/// (extradata starts with 1), and the AVI muxer does not convert on its own.
fn annexb_filter(
    target: Format,
    par: &AVCodecParameters,
    tb: ffi::AVRational,
) -> Result<Option<AVBSFContext>, EngineError> {
    let id = par.codec_id;
    if target != Format::Avi || !matches!(id, ffi::AV_CODEC_ID_H264 | ffi::AV_CODEC_ID_HEVC) {
        return Ok(None);
    }
    // SAFETY: extradata is `extradata_size` bytes when non-null.
    let length_prefixed =
        unsafe { !par.extradata.is_null() && par.extradata_size > 0 && *par.extradata == 1 };
    if !length_prefixed {
        return Ok(None);
    }
    let name = if id == ffi::AV_CODEC_ID_H264 { c"h264_mp4toannexb" } else { c"hevc_mp4toannexb" };
    let filter = AVBitStreamFilter::find_by_name(name)
        .ok_or_else(|| EngineError::new(ErrorCode::EngineMissing, format!("FFmpeg without {name:?}")))?;
    let mut b = AVBSFContextUninit::new(&filter);
    b.set_par_in(par);
    b.set_time_base_in(tb);
    Ok(Some(b.init().map_err(err(ErrorCode::CorruptFile, "bitstream filter"))?))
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
                "GIF and animated-image conversion arrive in phase 3 step 4",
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

    let actions = plan(&input, mux, target)?;
    // Never copy a stream we can't describe: if FFmpeg couldn't learn a video stream's size
    // or pixel format (no decoder for it), MP4/MOV headers would come out broken.
    for (st, a) in input.streams().iter().zip(&actions) {
        let par = st.codecpar();
        if *a == Action::Copy
            && kind(st) == Kind::Video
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
    let global_header = out.oformat().flags & ffi::AVFMT_GLOBALHEADER as i32 != 0;
    let mut lanes: Vec<Lane> = Vec::new();
    let mut methods: Vec<String> = Vec::new();
    let mut dropped = (0usize, 0usize); // (subtitles, other)
    let mut main_video = None;
    let mut next_out = 0usize;
    for (i, a) in actions.iter().enumerate() {
        let st = &input.streams()[i];
        let k = kind(st);
        let tb = st.time_base;
        let disposition = st.disposition;
        // SAFETY: valid stream.
        let src_meta = unsafe { (*st.as_ptr()).metadata };
        let (lane, par, out_tb) = match (a, k) {
            (Action::Drop, _) => {
                if k == Kind::Subtitle {
                    dropped.0 += 1;
                } else {
                    dropped.1 += 1;
                }
                lanes.push(Lane::Skip);
                continue;
            }
            (Action::Copy, _) => {
                let mut par = st.codecpar().clone();
                let bsf = annexb_filter(target, &par, tb)?;
                if let Some(b) = &bsf {
                    par = b.par_out().clone();
                }
                // SAFETY: plain field.
                unsafe { (*par.as_mut_ptr()).codec_tag = out_tag(target, par.codec_id) };
                if k == Kind::Video || k == Kind::Audio {
                    methods.push(format!("{}: copy", if k == Kind::Video { "video" } else { "audio" }));
                }
                (Lane::Copy { out: next_out, bsf }, par, tb)
            }
            (Action::Encode, Kind::Video) => {
                let (mut lane, par, name) = open_video_lane(&input, i, target, global_header)?;
                lane.out = next_out;
                methods.push(format!("video: {}", name.to_string_lossy()));
                let tb = lane.enc.time_base;
                (Lane::Video(Box::new(lane)), par, tb)
            }
            (Action::Encode, _) => {
                let par = st.codecpar().clone();
                let dec = audio::open_decoder(&par, tb)?;
                let t = audio::target(audio_format(target), false).expect("audio target");
                let enc = audio::open_encoder(&t, &dec, false, global_header)?;
                let mut p = audio::Pipeline::new(dec, enc)?;
                p.out_index = next_out;
                p.keep_start = true;
                methods.push(format!("audio: {}", t.encoder.to_string_lossy()));
                let par = p.enc.extract_codecpar();
                let tb = p.enc.time_base;
                (Lane::Audio(Box::new(p)), par, tb)
            }
        };
        if k == Kind::Video && main_video.is_none() {
            main_video = Some(i);
        }
        let mut o = out.new_stream();
        o.set_codecpar(par);
        o.set_time_base(out_tb);
        o.set_disposition(disposition);
        // SAFETY: metadata copy allocates as needed.
        unsafe { ffi::av_dict_copy(&mut (*o.as_mut_ptr()).metadata, src_meta, 0) };
        lanes.push(lane);
        next_out += 1;
    }
    // SAFETY: both contexts open.
    unsafe { ffi::av_dict_copy(&mut (*out.as_mut_ptr()).metadata, (*input.as_ptr()).metadata, 0) };

    out.write_header(&mut None).map_err(|e| {
        let code = write_errors.code_or(ErrorCode::EngineMissing);
        EngineError::new(code, format!("container refused these streams: {e}"))
    })?;

    let in_tbs: Vec<ffi::AVRational> = input.streams().iter().map(|s| s.time_base).collect();
    let out_tbs: Vec<ffi::AVRational> = out.streams().iter().map(|s| s.time_base).collect();
    // SAFETY: plain field reads.
    let (duration, start) = unsafe { ((*input.as_ptr()).duration, (*input.as_ptr()).start_time) };
    let total_s = if duration > 0 { duration as f64 / ffi::AV_TIME_BASE as f64 } else { 0.0 };
    let start_s = if start != ffi::AV_NOPTS_VALUE { start as f64 / ffi::AV_TIME_BASE as f64 } else { 0.0 };
    let mut last = 0.0f32;
    let mut report = |t: f64| {
        if total_s > 0.0 {
            let p = (((t - start_s) / total_s) * 100.0).clamp(0.0, 99.0) as f32;
            if p - last >= 1.0 {
                last = p;
                progress.percent(p);
            }
        }
    };
    let write_err = |what: &'static str| {
        let w = write_errors.clone();
        move |e: RsmpegError| EngineError::new(w.code_or(ErrorCode::IoError), format!("{what}: {e}"))
    };

    while let Some(mut pkt) = input.read_packet().map_err(err(ErrorCode::CorruptFile, "read"))? {
        let i = pkt.stream_index as usize;
        let Some(lane) = lanes.get_mut(i) else { continue };
        match lane {
            Lane::Skip => {}
            Lane::Copy { out: o, bsf } => {
                let o = *o;
                if Some(i) == main_video && pkt.dts != ffi::AV_NOPTS_VALUE {
                    report(pkt.dts as f64 * in_tbs[i].num as f64 / in_tbs[i].den as f64);
                }
                let mut write_one = |pkt: &mut AVPacket| {
                    pkt.rescale_ts(in_tbs[i], out_tbs[o]);
                    pkt.set_stream_index(o as i32);
                    pkt.set_pos(-1);
                    out.interleaved_write_frame(pkt).map_err(|e| {
                        EngineError::new(
                            write_errors.code_or(ErrorCode::IoError),
                            format!("write packet: {e}"),
                        )
                    })
                };
                match bsf.as_mut() {
                    None => write_one(&mut pkt)?,
                    Some(b) => {
                        b.send_packet(Some(&mut pkt))
                            .map_err(err(ErrorCode::CorruptFile, "bitstream filter"))?;
                        // Filtered output comes back in the same packet (an FFmpeg/rsmpeg rule).
                        // mp4toannexb never holds packets back, so no flush is needed at the end.
                        loop {
                            match b.receive_packet(&mut pkt) {
                                Ok(()) => write_one(&mut pkt)?,
                                Err(
                                    RsmpegError::BitstreamDrainError | RsmpegError::BitstreamFlushedError,
                                ) => break,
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
            Lane::Video(v) => {
                let o = v.out;
                match v.dec.send_packet(Some(&pkt)) {
                    Ok(()) => {}
                    Err(RsmpegError::DecoderFlushedError) => continue,
                    Err(_) => continue, // damaged packet
                }
                let at = v.drain_decoder(&mut out, out_tbs[o], &write_errors)?;
                if Some(i) == main_video
                    && let Some(t) = at
                {
                    report(t);
                }
            }
            Lane::Audio(p) => {
                let o = p.out_index;
                match p.dec.send_packet(Some(&pkt)) {
                    Ok(()) => {}
                    Err(_) => continue, // damaged packet
                }
                p.drain_decoder(&mut out, out_tbs[o], &write_errors)?;
            }
        }
    }

    // Flush every encoder: decoder -> encoder -> muxer.
    for lane in &mut lanes {
        match lane {
            Lane::Video(v) => {
                let o = v.out;
                let _ = v.dec.send_packet(None);
                v.drain_decoder(&mut out, out_tbs[o], &write_errors)?;
                if !v.decoded_any {
                    return Err(EngineError::new(ErrorCode::CorruptFile, "no video frame could be decoded"));
                }
                v.enc.send_frame(None).map_err(err(ErrorCode::IoError, "video encoder flush"))?;
                v.write_packets(&mut out, out_tbs[o], &write_errors)?;
            }
            Lane::Audio(p) => {
                let o = p.out_index;
                let _ = p.dec.send_packet(None);
                p.drain_decoder(&mut out, out_tbs[o], &write_errors)?;
                if p.decoded_any {
                    p.resample(None)?;
                    p.drain_fifo(true, &mut out, out_tbs[o], &write_errors)?;
                }
                p.enc.send_frame(None).map_err(err(ErrorCode::IoError, "audio encoder flush"))?;
                p.write_packets(&mut out, out_tbs[o], &write_errors)?;
            }
            Lane::Skip | Lane::Copy { .. } => {}
        }
    }
    out.write_trailer().map_err(write_err("write trailer"))?;
    progress.percent(100.0);

    let all_copied = methods.iter().all(|m| m.ends_with(": copy"));
    let mut method = if all_copied { "remux".to_owned() } else { format!("encode ({})", methods.join(", ")) };
    if dropped != (0, 0) {
        let mut parts = Vec::new();
        if dropped.0 > 0 {
            parts.push(format!("{} subtitle", dropped.0));
        }
        if dropped.1 > 0 {
            parts.push(format!("{} other", dropped.1));
        }
        method.push_str(&format!(" (dropped {} stream(s) the container can't hold)", parts.join(", ")));
    }
    Ok(Outcome { method })
}
