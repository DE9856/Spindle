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
    let by_size = (w as f64 * h as f64 * fps.min(60.0) * e.bits_per_pixel) as i64;
    let capped = if source > 0 { by_size.min(source) } else { by_size };
    capped.clamp(300_000, 40_000_000)
}

/// Open a decoder for video stream `index`; also returns its frame rate (30 if unknown).
fn open_video_decoder(
    input: &AVFormatContextInput,
    index: usize,
) -> Result<(AVCodecContext, ffi::AVRational), EngineError> {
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
    Ok((dec, fps))
}

/// What the video encoder needs to know about its input.
struct EncodeSpec {
    width: i32,
    height: i32,
    time_base: ffi::AVRational,
    fps: ffi::AVRational,
    sample_aspect_ratio: ffi::AVRational,
    /// Source video bitrate (0 = unknown): the output never asks for more.
    source_bitrate: i64,
    /// Source colour description (YUV sources only): colorspace, primaries, transfer.
    colour: Option<(ffi::AVColorSpace, ffi::AVColorPrimaries, ffi::AVColorTransferCharacteristic)>,
}

impl EncodeSpec {
    fn from_decoder(
        dec: &AVCodecContext,
        time_base: ffi::AVRational,
        fps: ffi::AVRational,
        bitrate: i64,
    ) -> Self {
        // SAFETY: returns a static descriptor or NULL.
        let desc = unsafe { ffi::av_pix_fmt_desc_get(dec.pix_fmt) };
        // SAFETY: non-null descriptors are valid.
        let rgb = !desc.is_null() && unsafe { (*desc).flags } & ffi::AV_PIX_FMT_FLAG_RGB as u64 != 0;
        EncodeSpec {
            width: dec.width,
            height: dec.height,
            time_base,
            fps,
            sample_aspect_ratio: dec.sample_aspect_ratio,
            source_bitrate: bitrate,
            colour: (!rgb).then_some((dec.colorspace, dec.color_primaries, dec.color_trc)),
        }
    }
}

/// Open the target's video encoder (yuv420p, even size). Returns it with its name.
fn open_video_encoder(
    spec: &EncodeSpec,
    target: Format,
    global_header: bool,
) -> Result<(AVCodecContext, &'static CStr), EngineError> {
    let fps_f = spec.fps.num as f64 / spec.fps.den as f64;
    let ve = video_encoder(target);
    let enc_codec = AVCodec::find_encoder_by_name(ve.name).ok_or_else(|| {
        EngineError::new(ErrorCode::EngineMissing, format!("FFmpeg built without the {:?} encoder", ve.name))
    })?;
    let mut enc = AVCodecContext::new(&enc_codec);
    // Even size: 4:2:0 chroma needs it.
    let (w, h) = (spec.width & !1, spec.height & !1);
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
        (*c).time_base = spec.time_base;
        (*c).framerate = spec.fps;
        (*c).sample_aspect_ratio = spec.sample_aspect_ratio;
        (*c).gop_size = (fps_f * 5.0).round().clamp(1.0, 600.0) as i32;
        (*c).thread_count = threads;
        if ve.bits_per_pixel > 0.0 {
            (*c).bit_rate = pick_bitrate(&ve, w, h, fps_f, spec.source_bitrate);
        }
        // Output is limited-range YUV; keep the source's colour description when it is YUV.
        (*c).color_range = ffi::AVCOL_RANGE_MPEG;
        if let Some((cs, prim, trc)) = spec.colour {
            (*c).colorspace = cs;
            (*c).color_primaries = prim;
            (*c).color_trc = trc;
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
    Ok((enc, ve.name))
}

fn open_video_lane(
    input: &AVFormatContextInput,
    index: usize,
    target: Format,
    global_header: bool,
) -> Result<(VideoLane, AVCodecParameters, &'static CStr), EngineError> {
    let st = &input.streams()[index];
    let par = st.codecpar();
    let (dec, fps) = open_video_decoder(input, index)?;
    let spec = EncodeSpec::from_decoder(&dec, st.time_base, fps, par.bit_rate);
    let (enc, name) = open_video_encoder(&spec, target, global_header)?;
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
    Ok((lane, out_par, name))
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

// ------------------------------------------------------------------------------------------
// GIF: video -> GIF, animated GIF/WebP -> video
// ------------------------------------------------------------------------------------------

/// GIFs longer than this get a warning in `method` (big files).
const GIF_WARN_S: f64 = 30.0;

/// Clockwise rotation (0/90/180/270) a player applies from the display matrix.
fn rotation(par: &ffi::AVCodecParameters) -> i32 {
    // SAFETY: side-data lookup on a valid parameter set; a display matrix is 9 x i32.
    unsafe {
        let sd = ffi::av_packet_side_data_get(
            par.coded_side_data,
            par.nb_coded_side_data,
            ffi::AV_PKT_DATA_DISPLAYMATRIX,
        );
        if sd.is_null() || (*sd).size < 36 {
            return 0;
        }
        let theta = -ffi::av_display_rotation_get((*sd).data as *const i32);
        if theta.is_nan() {
            return 0;
        }
        (((theta.round() as i32 % 360) + 360) % 360 + 45) / 90 * 90 % 360
    }
}

fn write_packets_to(
    enc: &mut AVCodecContext,
    out: &mut AVFormatContextOutput,
    index: usize,
    out_tb: ffi::AVRational,
    w: &WriteErrors,
) -> Result<(), EngineError> {
    write_packets_timed(enc, out, index, out_tb, w, &mut |_| None)
}

/// As `write_packets_to`; `duration(pts)` supplies a packet duration (encoder time base) when
/// the encoder left it unset, so the last frame keeps its display time.
fn write_packets_timed(
    enc: &mut AVCodecContext,
    out: &mut AVFormatContextOutput,
    index: usize,
    out_tb: ffi::AVRational,
    w: &WriteErrors,
    duration: &mut dyn FnMut(i64) -> Option<i64>,
) -> Result<(), EngineError> {
    loop {
        let mut pkt = match enc.receive_packet() {
            Ok(p) => p,
            Err(RsmpegError::EncoderDrainError | RsmpegError::EncoderFlushedError) => return Ok(()),
            Err(e) => return Err(EngineError::new(ErrorCode::IoError, format!("encode: {e}"))),
        };
        if pkt.duration <= 0
            && let Some(d) = duration(pkt.pts)
        {
            pkt.set_duration(d);
        }
        pkt.rescale_ts(enc.time_base, out_tb);
        pkt.set_stream_index(index as i32);
        out.interleaved_write_frame(&mut pkt)
            .map_err(|e| EngineError::new(w.code_or(ErrorCode::IoError), format!("write: {e}")))?;
    }
}

/// Video -> GIF: 12 fps, 480 px wide (never upscaled), one palette for the whole clip
/// (palettegen + paletteuse in one decode pass; frames are held until the palette is known,
/// bounded by 480 x h x 12 fps x duration).
fn video_to_gif(
    mut input: AVFormatContextInput,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    use rsmpeg::avfilter::AVFilterGraph;
    let index = match input.find_best_stream(ffi::AVMEDIA_TYPE_VIDEO) {
        Ok(Some((i, _))) => i,
        _ => return Err(EngineError::new(ErrorCode::NoStream, "no video stream")),
    };
    let (mut dec, _) = open_video_decoder(&input, index)?;
    let st = &input.streams()[index];
    let tb = st.time_base;
    let rot = match rotation(&st.codecpar()) {
        90 => "transpose=clock,",
        180 => "hflip,vflip,",
        270 => "transpose=cclock,",
        _ => "",
    };
    let sar = if rational_ok(dec.sample_aspect_ratio) { dec.sample_aspect_ratio } else { ra(1, 1) };
    let graph_spec = format!(
        "buffer@in=video_size={w}x{h}:pix_fmt={fmt}:time_base={tn}/{td}:pixel_aspect={sn}/{sd},\
         {rot}fps=12,scale=w='min(480\\,iw)':h=-1:flags=lanczos,split[a][b];\
         [a]palettegen=stats_mode=full[p];[b][p]paletteuse=dither=sierra2_4a,buffersink@out",
        w = dec.width,
        h = dec.height,
        fmt = dec.pix_fmt,
        tn = tb.num,
        td = tb.den,
        sn = sar.num,
        sd = sar.den,
    );
    let graph_spec = std::ffi::CString::new(graph_spec).expect("no NUL");
    let graph = AVFilterGraph::new();
    graph.parse_ptr(&graph_spec, None, None).map_err(err(ErrorCode::EngineMissing, "GIF filter graph"))?;
    graph.config().map_err(err(ErrorCode::EngineMissing, "GIF filter graph"))?;
    let (gw, gh, gtb) = {
        let sink = graph
            .get_filter(c"buffersink@out")
            .ok_or_else(|| EngineError::new(ErrorCode::EngineMissing, "buffersink missing"))?;
        (sink.get_w(), sink.get_h(), sink.get_time_base())
    };

    let gif = AVCodec::find_encoder_by_name(c"gif")
        .ok_or_else(|| EngineError::new(ErrorCode::EngineMissing, "FFmpeg built without the gif encoder"))?;
    let mut enc = AVCodecContext::new(&gif);
    // SAFETY: plain fields on an unopened codec context.
    unsafe {
        let c = enc.as_mut_ptr();
        (*c).width = gw;
        (*c).height = gh;
        (*c).pix_fmt = ffi::AV_PIX_FMT_PAL8;
        (*c).time_base = gtb;
    }
    enc.open(None).map_err(err(ErrorCode::EngineMissing, "open gif encoder"))?;
    let (mut out, write_errors) = open_output(c"gif", output)?;
    {
        let mut o = out.new_stream();
        o.set_codecpar(enc.extract_codecpar());
        o.set_time_base(enc.time_base);
    }
    out.write_header(&mut None).map_err(|e| {
        EngineError::new(write_errors.code_or(ErrorCode::IoError), format!("write header: {e}"))
    })?;
    let out_tb = out.streams()[0].time_base;

    // SAFETY: plain field reads.
    let (duration, start) = unsafe { ((*input.as_ptr()).duration, (*input.as_ptr()).start_time) };
    let total_s = if duration > 0 { duration as f64 / ffi::AV_TIME_BASE as f64 } else { 0.0 };
    let start_s = if start != ffi::AV_NOPTS_VALUE { start as f64 / ffi::AV_TIME_BASE as f64 } else { 0.0 };
    let mut last_pct = 0.0f32;
    let mut decoded_any = false;
    let mut last_pts: Option<i64> = None;

    // Decoder -> buffer source; buffer sink -> encoder. `None` packet = flush everything.
    let mut step = |pkt: Option<&AVPacket>,
                    dec: &mut AVCodecContext,
                    enc: &mut AVCodecContext,
                    out: &mut AVFormatContextOutput|
     -> Result<(), EngineError> {
        if dec.send_packet(pkt).is_err() && pkt.is_some() {
            return Ok(()); // damaged packet
        }
        loop {
            let mut frame = match dec.receive_frame() {
                Ok(f) => f,
                Err(_) => break,
            };
            decoded_any = true;
            let pts = frame.best_effort_timestamp;
            let pts = if pts == ffi::AV_NOPTS_VALUE { last_pts.map_or(0, |p| p + 1) } else { pts };
            if last_pts.is_some_and(|l| pts <= l) {
                continue;
            }
            last_pts = Some(pts);
            frame.set_pts(pts);
            if total_s > 0.0 {
                let t = pts as f64 * tb.num as f64 / tb.den as f64;
                // Decoding is most of the work; the palette pass at the end is quick.
                let p = (((t - start_s) / total_s) * 95.0).clamp(0.0, 95.0) as f32;
                if p - last_pct >= 1.0 {
                    last_pct = p;
                    progress.percent(p);
                }
            }
            let mut src = graph.get_filter(c"buffer@in").expect("buffer source");
            src.buffersrc_add_frame(Some(frame), None).map_err(err(ErrorCode::CorruptFile, "GIF filter"))?;
        }
        if pkt.is_none() {
            let mut src = graph.get_filter(c"buffer@in").expect("buffer source");
            src.buffersrc_add_frame(None, None).map_err(err(ErrorCode::CorruptFile, "GIF filter"))?;
        }
        let mut sink = graph.get_filter(c"buffersink@out").expect("buffer sink");
        loop {
            match sink.buffersink_get_frame(None) {
                Ok(mut f) => {
                    // SAFETY: plain field; let the encoder pick frame types.
                    unsafe { (*f.as_mut_ptr()).pict_type = ffi::AV_PICTURE_TYPE_NONE };
                    enc.send_frame(Some(&f)).map_err(err(ErrorCode::IoError, "encode gif"))?;
                    write_packets_to(enc, out, 0, out_tb, &write_errors)?;
                }
                Err(RsmpegError::BufferSinkDrainError | RsmpegError::BufferSinkEofError) => break,
                Err(e) => return Err(EngineError::new(ErrorCode::CorruptFile, format!("GIF filter: {e}"))),
            }
        }
        Ok(())
    };
    while let Some(pkt) = input.read_packet().map_err(err(ErrorCode::CorruptFile, "read"))? {
        if pkt.stream_index as usize == index {
            step(Some(&pkt), &mut dec, &mut enc, &mut out)?;
        }
    }
    step(None, &mut dec, &mut enc, &mut out)?;
    if !decoded_any {
        return Err(EngineError::new(ErrorCode::CorruptFile, "no video frame could be decoded"));
    }
    enc.send_frame(None).map_err(err(ErrorCode::IoError, "gif encoder flush"))?;
    write_packets_to(&mut enc, &mut out, 0, out_tb, &write_errors)?;
    out.write_trailer().map_err(|e| {
        EngineError::new(write_errors.code_or(ErrorCode::IoError), format!("write trailer: {e}"))
    })?;
    progress.percent(100.0);
    let mut method = format!("encode (gif: {gw}x{gh}, 12 fps)");
    if total_s > GIF_WARN_S {
        method.push_str(&format!(" warning: {total_s:.0} s long, GIFs this long are big files"));
    }
    Ok(Outcome { method })
}

/// Animated GIF/WebP -> video (MP4/MKV/MOV: H.264, WebM: AV1). Frames come from libvips
/// (transparency flattened on white); each keeps its own display time.
pub fn convert_animation(
    input: Box<dyn Input>,
    detected: Detected,
    target: Format,
    options: &Options,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    init();
    let mux = muxer(target).ok_or_else(|| {
        EngineError::new(ErrorCode::UnsupportedFormat, format!("{target:?} is not a video target"))
    })?;
    let anim = crate::image::animation(input, detected.format, options)?;
    let n = anim.delays_ms.len();
    let total_ms: i64 = anim.delays_ms.iter().map(|d| *d as i64).sum();
    let fps = ((n as f64 * 1000.0 / total_ms.max(1) as f64).round() as i32).clamp(1, 60);
    let spec = EncodeSpec {
        width: anim.width,
        height: anim.height,
        time_base: ra(1, 1000),
        fps: ra(fps, 1),
        sample_aspect_ratio: ra(1, 1),
        source_bitrate: 0,
        colour: None,
    };
    let (mut out, write_errors) = open_output(mux, output)?;
    let global_header = out.oformat().flags & ffi::AVFMT_GLOBALHEADER as i32 != 0;
    let (mut enc, name) = open_video_encoder(&spec, target, global_header)?;
    {
        let mut o = out.new_stream();
        o.set_codecpar(enc.extract_codecpar());
        o.set_time_base(enc.time_base);
    }
    out.write_header(&mut None).map_err(|e| {
        EngineError::new(write_errors.code_or(ErrorCode::IoError), format!("write header: {e}"))
    })?;
    let out_tb = out.streams()[0].time_base;

    let (w, h) = (anim.width, anim.height);
    let mut sws = SwsContext::get_context(
        w,
        h,
        ffi::AV_PIX_FMT_RGB24,
        enc.width,
        enc.height,
        ffi::AV_PIX_FMT_YUV420P,
        ffi::SWS_BILINEAR,
        None,
        None,
        None,
    )
    .ok_or_else(|| EngineError::new(ErrorCode::EngineMissing, "swscale context"))?;
    let frame_bytes = w as usize * h as usize * 3;
    let mut t: i64 = 0;
    // Frame start (ms) -> display time (ms): packets get their frame's duration.
    let mut durations: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    for (i, delay) in anim.delays_ms.iter().enumerate() {
        let mut rgb = AVFrame::new();
        rgb.set_format(ffi::AV_PIX_FMT_RGB24);
        rgb.set_width(w);
        rgb.set_height(h);
        rgb.alloc_buffer().map_err(err(ErrorCode::IoError, "frame"))?;
        let src = &anim.rgb[i * frame_bytes..(i + 1) * frame_bytes];
        let stride = rgb.linesize[0] as usize;
        for y in 0..h as usize {
            let row = &src[y * w as usize * 3..(y + 1) * w as usize * 3];
            // SAFETY: the frame buffer has `h` rows of `linesize[0]` >= w * 3 bytes.
            unsafe { std::ptr::copy_nonoverlapping(row.as_ptr(), rgb.data[0].add(y * stride), row.len()) };
        }
        let mut yuv = AVFrame::new();
        yuv.set_format(ffi::AV_PIX_FMT_YUV420P);
        yuv.set_width(enc.width);
        yuv.set_height(enc.height);
        yuv.alloc_buffer().map_err(err(ErrorCode::IoError, "frame"))?;
        sws.scale_frame(&rgb, 0, h, &mut yuv).map_err(err(ErrorCode::CorruptFile, "scale"))?;
        yuv.set_pts(t);
        // SAFETY: plain fields.
        unsafe { (*yuv.as_mut_ptr()).duration = *delay as i64 };
        durations.insert(t, *delay as i64);
        t += *delay as i64;
        enc.send_frame(Some(&yuv)).map_err(err(ErrorCode::IoError, "encode video"))?;
        write_packets_timed(&mut enc, &mut out, 0, out_tb, &write_errors, &mut |p| durations.remove(&p))?;
        progress.percent(((i + 1) as f32 / n as f32 * 99.0).min(99.0));
    }
    enc.send_frame(None).map_err(err(ErrorCode::IoError, "video encoder flush"))?;
    write_packets_timed(&mut enc, &mut out, 0, out_tb, &write_errors, &mut |p| durations.remove(&p))?;
    out.write_trailer().map_err(|e| {
        EngineError::new(write_errors.code_or(ErrorCode::IoError), format!("write trailer: {e}"))
    })?;
    progress.percent(100.0);
    Ok(Outcome { method: format!("encode (video: {}, {n} frames)", name.to_string_lossy()) })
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
        Category::Video => {}
        Category::Audio => return Err(EngineError::new(ErrorCode::NoStream, "audio file has no video")),
        _ => {
            return Err(EngineError::new(
                ErrorCode::UnsupportedFormat,
                format!("{:?} is not a video", detected.format),
            ));
        }
    }
    init();
    let mux = if target == Format::Gif {
        c"gif"
    } else {
        muxer(target).ok_or_else(|| {
            EngineError::new(ErrorCode::UnsupportedFormat, format!("{target:?} is not a video target"))
        })?
    };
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
    if target == Format::Gif {
        return video_to_gif(input, output, progress);
    }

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
