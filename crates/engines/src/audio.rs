//! Audio conversion with the FFmpeg libraries (via `rsmpeg`), reading and writing through
//! Rust-owned handles (custom AVIOContext).
//!
//! - The demuxer is forced from the detected format: FFmpeg never probes arbitrary demuxers.
//! - Remux (stream copy) when the target container takes the codec as is; else decode ->
//!   filter (`aformat`: sample format, rate, layout, frame size) -> encode.
//! - Encoders are always chosen **by name** and are all LGPL-compatible (`aac`, `libmp3lame`,
//!   `libopus`, `libvorbis`, `flac`, `pcm_*`). Never `libfdk_aac` or any default lookup,
//!   which can pick a GPL/nonfree encoder on GPL builds of FFmpeg.
//! - Container and stream metadata (tags) are copied.
//!
//! Also used for "video -> audio" targets: the best audio stream of a video is converted.

pub use crate::ff::ffmpeg_license;
use crate::ff::{demuxer, err, init, input_io, open_output, require_streams};
use crate::{EngineError, Input, Options, Outcome, Output, Progress, WriteErrors};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVPacket};
use rsmpeg::avformat::{AVFormatContextInput, AVFormatContextOutput, AVIOContextContainer, AVInputFormat};
use rsmpeg::avutil::{AVAudioFifo, AVChannelLayout, AVDictionary, AVFrame, ra};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use rsmpeg::swresample::SwrContext;
use spindle_core::{Detected, ErrorCode, Format};
use std::ffi::CStr;
use std::io::SeekFrom;

const TRUNCATION_TOLERANCE_S: f64 = 1.0;

// ------------------------------------------------------------------------------------------
// Targets
// ------------------------------------------------------------------------------------------

/// Encoder settings for one audio target.
pub(crate) struct Target {
    muxer: &'static CStr,
    pub(crate) encoder: &'static CStr,
    /// Codec IDs the container accepts as-is (remux).
    copyable: &'static [ffi::AVCodecID],
    bit_rate: i64,
    /// VBR quality (`global_quality` in lambda units), if any.
    vbr_quality: Option<i32>,
    max_channels: i32,
    /// Allowed sample rates (preferred first); empty = keep the source rate.
    rates: &'static [i32],
    /// Encoder private options.
    options: &'static [(&'static CStr, &'static CStr)],
}

pub(crate) fn target(f: Format, hi_res: bool) -> Option<Target> {
    use ffi::*;
    const LAMBDA: i32 = FF_QP2LAMBDA as i32;
    const PCM: &[AVCodecID] = &[
        AV_CODEC_ID_PCM_S16LE,
        AV_CODEC_ID_PCM_S24LE,
        AV_CODEC_ID_PCM_S32LE,
        AV_CODEC_ID_PCM_F32LE,
        AV_CODEC_ID_PCM_U8,
    ];
    Some(match f {
        // MP3: LAME VBR q2 (~190 kbps).
        Format::Mp3 => Target {
            muxer: c"mp3",
            encoder: c"libmp3lame",
            copyable: &[AV_CODEC_ID_MP3],
            bit_rate: 0,
            vbr_quality: Some(2 * LAMBDA),
            max_channels: 2,
            rates: &[44100, 48000, 32000, 22050, 24000, 16000, 11025, 12000, 8000],
            options: &[],
        },
        // M4A: FFmpeg's own AAC (LGPL), 192 kbps.
        Format::M4a => Target {
            muxer: c"ipod",
            encoder: c"aac",
            // `fast` coder: 2x faster than the default `twoloop`, same size at 192k
            // (`.project-memory/perf.md`).
            copyable: &[AV_CODEC_ID_AAC, AV_CODEC_ID_ALAC],
            bit_rate: 192_000,
            vbr_quality: None,
            max_channels: 8,
            rates: &[],
            options: &[(c"aac_coder", c"fast")],
        },
        // Opus 128 kbps; Opus always runs at 48 kHz.
        Format::Opus => Target {
            muxer: c"opus",
            encoder: c"libopus",
            copyable: &[AV_CODEC_ID_OPUS],
            bit_rate: 128_000,
            vbr_quality: None,
            max_channels: 2,
            rates: &[48000],
            options: &[],
        },
        // OGG: Vorbis q5 (~160 kbps).
        Format::Ogg => Target {
            muxer: c"ogg",
            encoder: c"libvorbis",
            copyable: &[AV_CODEC_ID_VORBIS],
            bit_rate: 0,
            vbr_quality: Some(5 * LAMBDA),
            max_channels: 8,
            rates: &[],
            options: &[],
        },
        Format::Flac => Target {
            muxer: c"flac",
            encoder: c"flac",
            copyable: &[AV_CODEC_ID_FLAC],
            bit_rate: 0,
            vbr_quality: None,
            max_channels: 8,
            rates: &[],
            options: &[],
        },
        Format::Wav => Target {
            muxer: c"wav",
            encoder: if hi_res { c"pcm_s24le" } else { c"pcm_s16le" },
            copyable: PCM,
            bit_rate: 0,
            vbr_quality: None,
            max_channels: 8,
            rates: &[],
            options: &[],
        },
        _ => return None,
    })
}

/// Pick the source rate if allowed, else the closest allowed (ties: the first listed).
fn pick_rate(src: i32, allowed: &[i32]) -> i32 {
    if allowed.is_empty() || allowed.contains(&src) {
        return src;
    }
    *allowed.iter().min_by_key(|r| (**r - src).abs()).expect("non-empty")
}

// ------------------------------------------------------------------------------------------
// Conversion
// ------------------------------------------------------------------------------------------

struct Source {
    ctx: AVFormatContextInput,
    index: usize,
    time_base: ffi::AVRational,
    /// Declared length in seconds, if the container states it reliably.
    declared_s: Option<f64>,
}

/// Containers whose duration comes from an index/header (not a bitrate estimate),
/// so a big shortfall means the file is truncated.
fn reliable_duration(f: Format) -> bool {
    matches!(f, Format::Flac | Format::Wav | Format::Aiff | Format::M4a | Format::Mp4 | Format::Mov)
}

/// WAV/AIFF: FFmpeg clamps a data chunk that runs past the end of the file, so a truncated
/// file would convert "fine" but short. Check the declared size ourselves.
/// Sizes 0 and 0xFFFFFFFF mean "unknown" (streaming writers) and are allowed.
fn check_pcm_container(input: &mut dyn Input, format: Format) -> Result<(), EngineError> {
    let io = |e: std::io::Error| EngineError::new(crate::io_code(&e), e.to_string());
    let len = input.seek(SeekFrom::End(0)).map_err(io)?;
    input.seek(SeekFrom::Start(0)).map_err(io)?;
    let mut head = vec![0u8; 64 * 1024];
    let mut got = 0;
    while got < head.len() {
        match input.read(&mut head[got..]).map_err(io)? {
            0 => break,
            n => got += n,
        }
    }
    input.seek(SeekFrom::Start(0)).map_err(io)?;
    let head = &head[..got];
    let (data_id, little, mut pos): (&[u8; 4], bool, usize) = match format {
        Format::Wav => (b"data", true, 12),
        Format::Aiff => (b"SSND", false, 12),
        _ => return Ok(()),
    };
    while pos + 8 <= head.len() {
        let id = &head[pos..pos + 4];
        let raw = [head[pos + 4], head[pos + 5], head[pos + 6], head[pos + 7]];
        let size = if little { u32::from_le_bytes(raw) } else { u32::from_be_bytes(raw) } as u64;
        if id == data_id {
            let available = len.saturating_sub(pos as u64 + 8);
            if size != 0 && size != u32::MAX as u64 && size > available {
                return Err(EngineError::new(
                    ErrorCode::CorruptFile,
                    format!("truncated: header says {size} bytes of audio, file has {available}"),
                ));
            }
            return Ok(());
        }
        pos += 8 + size as usize + (size as usize & 1); // chunks are padded to even sizes
    }
    Ok(())
}

fn open_source(mut input: Box<dyn Input>, format: Format) -> Result<Source, EngineError> {
    check_pcm_container(&mut *input, format)?;
    let name = demuxer(format).ok_or_else(|| {
        EngineError::new(ErrorCode::UnsupportedFormat, format!("no demuxer for {format:?}"))
    })?;
    let fmt = AVInputFormat::find(name).ok_or_else(|| {
        EngineError::new(ErrorCode::EngineMissing, format!("FFmpeg built without {name:?} demuxer"))
    })?;
    let ctx = AVFormatContextInput::builder()
        .format(&fmt)
        .io_context(AVIOContextContainer::Custom(input_io(input)?))
        .open()
        .map_err(err(ErrorCode::CorruptFile, "open"))?;
    require_streams(&ctx)?;
    let index = match ctx.find_best_stream(ffi::AVMEDIA_TYPE_AUDIO) {
        Ok(Some((i, _))) => i,
        _ => return Err(EngineError::new(ErrorCode::NoStream, "no audio stream")),
    };
    let stream = &ctx.streams()[index];
    let time_base = stream.time_base;
    // Stream duration, else the container's (WAV/AIFF only set the latter, from the header).
    // SAFETY: plain field read on an open context.
    let container = unsafe { (*ctx.as_ptr()).duration };
    let declared_s = if !reliable_duration(format) {
        None
    } else if stream.duration > 0 {
        Some(stream.duration as f64 * time_base.num as f64 / time_base.den as f64)
    } else if container > 0 {
        Some(container as f64 / ffi::AV_TIME_BASE as f64)
    } else {
        None
    };
    Ok(Source { ctx, index, time_base, declared_s })
}

/// Copy container-level and stream-level tags.
fn copy_metadata(src: &Source, out: &mut AVFormatContextOutput) {
    // SAFETY: both contexts are open; av_dict_copy allocates the destination as needed.
    unsafe {
        let inp = src.ctx.as_ptr();
        let o = out.as_mut_ptr();
        ffi::av_dict_copy(&mut (*o).metadata, (*inp).metadata, 0);
        let in_stream = *(*inp).streams.add(src.index);
        let out_stream = *(*o).streams;
        ffi::av_dict_copy(&mut (*out_stream).metadata, (*in_stream).metadata, 0);
        // Ogg/Opus/FLAC keep tags per stream: merge the container tags there too.
        ffi::av_dict_copy(&mut (*out_stream).metadata, (*inp).metadata, ffi::AV_DICT_DONT_OVERWRITE as i32);
    }
}

fn check_complete(src: &Source, got_s: f64) -> Result<(), EngineError> {
    match src.declared_s {
        Some(want) if got_s + TRUNCATION_TOLERANCE_S < want => {
            Err(EngineError::new(ErrorCode::CorruptFile, format!("truncated: {got_s:.1} s of {want:.1} s")))
        }
        _ => Ok(()),
    }
}

struct Progressor<'a> {
    total_s: f64,
    last: f32,
    sink: &'a mut dyn Progress,
}

impl Progressor<'_> {
    fn at(&mut self, seconds: f64) {
        if self.total_s > 0.0 {
            let p = ((seconds / self.total_s) * 100.0).clamp(0.0, 99.0) as f32;
            if p - self.last >= 1.0 {
                self.last = p;
                self.sink.percent(p);
            }
        }
    }
}

fn remux(
    mut src: Source,
    t: &Target,
    output: Box<dyn Output>,
    prog: &mut Progressor,
) -> Result<(), EngineError> {
    let (mut out, write_errors) = open_output(t.muxer, output)?;
    let write_err = |what: &'static str| {
        let we = write_errors.clone();
        move |e: RsmpegError| EngineError::new(we.code_or(ErrorCode::IoError), format!("{what}: {e}"))
    };
    {
        let par = src.ctx.streams()[src.index].codecpar().clone();
        let mut st = out.new_stream();
        st.set_codecpar(par);
        st.set_time_base(src.time_base);
        // SAFETY: plain field on a live stream; a tag from another container may not fit.
        unsafe { (*st.codecpar_mut().as_mut_ptr()).codec_tag = 0 };
    }
    copy_metadata(&src, &mut out);
    out.write_header(&mut None).map_err(write_err("write header"))?;
    let out_tb = out.streams()[0].time_base;
    let mut last_end = 0i64;
    while let Some(mut pkt) = src.ctx.read_packet().map_err(err(ErrorCode::CorruptFile, "read"))? {
        if pkt.stream_index as usize != src.index {
            continue;
        }
        last_end = last_end.max(pkt.pts.max(pkt.dts) + pkt.duration);
        prog.at(last_end as f64 * src.time_base.num as f64 / src.time_base.den as f64);
        pkt.rescale_ts(src.time_base, out_tb);
        pkt.set_stream_index(0);
        pkt.set_pos(-1);
        out.interleaved_write_frame(&mut pkt).map_err(write_err("write"))?;
    }
    check_complete(&src, last_end as f64 * src.time_base.num as f64 / src.time_base.den as f64)?;
    out.write_trailer().map_err(write_err("write trailer"))
}

/// Decoder -> resampler (format, rate, channel mix) -> FIFO (encoder frame size) -> encoder.
/// (No libavfilter: it alone pulled 267 shared libraries and ~68 ms into every start.)
/// Also drives audio tracks inside video conversions (`video.rs`), with `out_index` and
/// `keep_start` set.
pub(crate) struct Pipeline {
    pub(crate) dec: AVCodecContext,
    swr: SwrContext,
    fifo: AVAudioFifo,
    pub(crate) enc: AVCodecContext,
    /// Samples per encoder frame (0 = any size).
    frame_size: i32,
    pub(crate) in_samples: i64,
    out_samples: i64,
    pub(crate) decoded_any: bool,
    /// Output stream this pipeline writes to.
    pub(crate) out_index: usize,
    /// Start the output at the first decoded frame's time (keeps A/V sync in videos whose
    /// streams don't start at 0); audio-only output starts at 0.
    pub(crate) keep_start: bool,
    /// First frame's pts in encoder time base, once seen.
    start: Option<i64>,
}

/// A copy of `l`, or the default layout for its channel count when the order is unknown.
fn usable_layout(l: &ffi::AVChannelLayout) -> AVChannelLayout {
    let mut out = AVChannelLayout::from_nb_channels(l.nb_channels);
    if l.order != ffi::AV_CHANNEL_ORDER_UNSPEC {
        // SAFETY: deep copy between valid layouts.
        unsafe { ffi::av_channel_layout_copy(out.as_mut_ptr(), l) };
    }
    out
}

/// Chunk size for encoders that take any frame size (PCM, FLAC).
const ANY_FRAME: i32 = 4096;

impl Pipeline {
    pub(crate) fn new(dec: AVCodecContext, enc: AVCodecContext) -> Result<Self, EngineError> {
        let e = |what| err(ErrorCode::EngineMissing, what);
        let in_layout = usable_layout(&dec.ch_layout);
        let mut swr = SwrContext::new(
            &enc.ch_layout,
            enc.sample_fmt,
            enc.sample_rate,
            &in_layout,
            dec.sample_fmt,
            dec.sample_rate,
        )
        .map_err(e("resampler"))?;
        swr.init().map_err(e("resampler init"))?;
        let variable = enc.codec().capabilities & ffi::AV_CODEC_CAP_VARIABLE_FRAME_SIZE as i32 != 0;
        let frame_size = if enc.frame_size > 0 && !variable { enc.frame_size } else { 0 };
        let fifo = AVAudioFifo::new(enc.sample_fmt, enc.ch_layout.nb_channels, frame_size.max(ANY_FRAME));
        Ok(Pipeline {
            dec,
            swr,
            fifo,
            enc,
            frame_size,
            in_samples: 0,
            out_samples: 0,
            decoded_any: false,
            out_index: 0,
            keep_start: false,
            start: None,
        })
    }

    /// Resample `input` (None = flush the resampler's delay) into the FIFO.
    pub(crate) fn resample(&mut self, input: Option<&AVFrame>) -> Result<(), EngineError> {
        let mut out = AVFrame::new();
        out.set_format(self.enc.sample_fmt);
        out.set_sample_rate(self.enc.sample_rate);
        out.set_ch_layout(usable_layout(&self.enc.ch_layout).into_inner());
        // Unallocated output: swr_convert_frame sizes and allocates it.
        self.swr.convert_frame(input, &mut out).map_err(err(ErrorCode::CorruptFile, "resample"))?;
        if out.nb_samples > 0 {
            // SAFETY: `out` holds nb_samples samples in the FIFO's format and channel count.
            unsafe { self.fifo.write(out.data.as_ptr(), out.nb_samples) }
                .map_err(err(ErrorCode::IoError, "audio fifo"))?;
        }
        Ok(())
    }

    /// Encode full frames from the FIFO; with `last`, also the remainder.
    pub(crate) fn drain_fifo(
        &mut self,
        last: bool,
        out: &mut AVFormatContextOutput,
        out_tb: ffi::AVRational,
        w: &WriteErrors,
    ) -> Result<(), EngineError> {
        let want = if self.frame_size > 0 { self.frame_size } else { ANY_FRAME };
        loop {
            let have = self.fifo.size();
            if have == 0 || (have < want && !last) {
                return Ok(());
            }
            let n = have.min(want);
            // A short last frame only if the encoder allows it; else pad with silence.
            let small_last = self.enc.codec().capabilities & ffi::AV_CODEC_CAP_SMALL_LAST_FRAME as i32 != 0;
            let alloc = if n < want && self.frame_size > 0 && !small_last { want } else { n };
            let mut f = AVFrame::new();
            f.set_format(self.enc.sample_fmt);
            f.set_sample_rate(self.enc.sample_rate);
            f.set_ch_layout(usable_layout(&self.enc.ch_layout).into_inner());
            f.set_nb_samples(alloc);
            f.alloc_buffer().map_err(err(ErrorCode::IoError, "frame"))?;
            // SAFETY: frame buffers hold `alloc` >= `n` samples; silence fills the padding.
            unsafe {
                if alloc > n {
                    ffi::av_samples_set_silence(
                        f.data_mut().as_mut_ptr(),
                        0,
                        alloc,
                        self.enc.ch_layout.nb_channels,
                        self.enc.sample_fmt,
                    );
                }
                self.fifo.read(f.data.as_ptr(), n).map_err(err(ErrorCode::IoError, "audio fifo"))?;
            }
            f.set_pts(self.start.unwrap_or(0) + self.out_samples);
            self.out_samples += alloc as i64;
            self.enc.send_frame(Some(&f)).map_err(err(ErrorCode::IoError, "encode"))?;
            self.write_packets(out, out_tb, w)?;
        }
    }

    pub(crate) fn write_packets(
        &mut self,
        out: &mut AVFormatContextOutput,
        out_tb: ffi::AVRational,
        w: &WriteErrors,
    ) -> Result<(), EngineError> {
        loop {
            let mut pkt: AVPacket = match self.enc.receive_packet() {
                Ok(p) => p,
                Err(RsmpegError::EncoderDrainError | RsmpegError::EncoderFlushedError) => return Ok(()),
                Err(e) => return Err(EngineError::new(ErrorCode::IoError, format!("encode: {e}"))),
            };
            pkt.rescale_ts(self.enc.time_base, out_tb);
            pkt.set_stream_index(self.out_index as i32);
            out.interleaved_write_frame(&mut pkt)
                .map_err(|e| EngineError::new(w.code_or(ErrorCode::IoError), format!("write: {e}")))?;
        }
    }

    /// Decoded frames -> resampler -> FIFO -> encoder.
    pub(crate) fn drain_decoder(
        &mut self,
        out: &mut AVFormatContextOutput,
        out_tb: ffi::AVRational,
        w: &WriteErrors,
    ) -> Result<(), EngineError> {
        loop {
            let mut frame: AVFrame = match self.dec.receive_frame() {
                Ok(f) => f,
                Err(RsmpegError::DecoderDrainError | RsmpegError::DecoderFlushedError) => return Ok(()),
                // A damaged packet: skip it, as players do. A file with *no* good audio
                // fails below (`decoded_any`); a truncated one fails `check_complete`.
                Err(_) => return Ok(()),
            };
            self.decoded_any = true;
            if self.keep_start && self.start.is_none() {
                let ts = frame.best_effort_timestamp;
                // SAFETY: plain rescale of an integer between two valid time bases.
                self.start = Some(if ts == ffi::AV_NOPTS_VALUE {
                    0
                } else {
                    unsafe { ffi::av_rescale_q(ts, self.dec.pkt_timebase, self.enc.time_base) }
                });
            }
            self.in_samples += frame.nb_samples as i64;
            // Same labelling as the resampler's input (an unspecified order such as a plain
            // WAV's "2 channels" becomes the default layout), or swr reports "Input changed".
            if frame.ch_layout.order == ffi::AV_CHANNEL_ORDER_UNSPEC {
                frame.set_ch_layout(usable_layout(&frame.ch_layout).into_inner());
            }
            self.resample(Some(&frame))?;
            self.drain_fifo(false, out, out_tb, w)?;
        }
    }
}

fn is_hi_res(par: &ffi::AVCodecParameters) -> bool {
    use ffi::*;
    let lossless = matches!(
        par.codec_id,
        AV_CODEC_ID_FLAC
            | AV_CODEC_ID_ALAC
            | AV_CODEC_ID_WAVPACK
            | AV_CODEC_ID_PCM_S24LE
            | AV_CODEC_ID_PCM_S24BE
            | AV_CODEC_ID_PCM_S32LE
            | AV_CODEC_ID_PCM_S32BE
            | AV_CODEC_ID_PCM_F32LE
            | AV_CODEC_ID_PCM_F32BE
    );
    lossless && par.bits_per_raw_sample.max(par.bits_per_coded_sample) > 16
}

/// Open a decoder for one audio stream.
pub(crate) fn open_decoder(
    par: &ffi::AVCodecParameters,
    time_base: ffi::AVRational,
) -> Result<AVCodecContext, EngineError> {
    let dec_codec = AVCodec::find_decoder(par.codec_id).ok_or_else(|| {
        EngineError::new(ErrorCode::EngineMissing, format!("no decoder for codec {}", par.codec_id))
    })?;
    let mut dec = AVCodecContext::new(&dec_codec);
    // SAFETY: `par` is a valid, initialised parameter set (copied by FFmpeg).
    let ret = unsafe { ffi::avcodec_parameters_to_context(dec.as_mut_ptr(), par) };
    if ret < 0 {
        return Err(EngineError::new(ErrorCode::CorruptFile, format!("decoder params: error {ret}")));
    }
    dec.set_pkt_timebase(time_base);
    dec.open(None).map_err(err(ErrorCode::CorruptFile, "open decoder"))?;
    if dec.sample_rate <= 0 || dec.ch_layout.nb_channels <= 0 {
        return Err(EngineError::new(ErrorCode::CorruptFile, "no sample rate / channels"));
    }
    Ok(dec)
}

/// Open the encoder for `t`, matched to the decoder's rate and channels.
/// `global_header`: the muxer wants codec headers in extradata (MP4, MKV, ...).
/// `level`: the encoder's `compression_level` (FLAC, from the quality preset); `None` keeps
/// its default.
pub(crate) fn open_encoder(
    t: &Target,
    dec: &AVCodecContext,
    hi_res: bool,
    global_header: bool,
    level: Option<i32>,
) -> Result<AVCodecContext, EngineError> {
    // Encoder: by name only (see module docs).
    let enc_codec = AVCodec::find_encoder_by_name(t.encoder).ok_or_else(|| {
        EngineError::new(
            ErrorCode::EngineMissing,
            format!("FFmpeg built without the {:?} encoder", t.encoder),
        )
    })?;
    let mut enc = AVCodecContext::new(&enc_codec);
    let rate = pick_rate(dec.sample_rate, t.rates);
    let channels = dec.ch_layout.nb_channels.min(t.max_channels);
    let layout =
        if channels == dec.ch_layout.nb_channels && dec.ch_layout.order != ffi::AV_CHANNEL_ORDER_UNSPEC {
            let mut l = AVChannelLayout::from_nb_channels(channels);
            // SAFETY: deep copy between valid layouts.
            unsafe { ffi::av_channel_layout_copy(l.as_mut_ptr(), &dec.ch_layout) };
            l
        } else {
            AVChannelLayout::from_nb_channels(channels)
        };
    let fmts = enc
        .get_supported_sample_fmts(Some(&enc_codec))
        .map_err(err(ErrorCode::EngineMissing, "sample formats"))?;
    let want = if t.encoder == c"flac" && hi_res { ffi::AV_SAMPLE_FMT_S32 } else { ffi::AV_SAMPLE_FMT_FLTP };
    let fmt = fmts.iter().copied().find(|f| *f == want).or_else(|| fmts.first().copied()).unwrap_or(want);
    enc.set_sample_fmt(fmt);
    enc.set_sample_rate(rate);
    enc.set_ch_layout(layout.into_inner());
    enc.set_time_base(ra(1, rate));
    if t.bit_rate > 0 {
        enc.set_bit_rate(t.bit_rate);
    }
    // SAFETY: plain fields on an unopened codec context.
    unsafe {
        let c = enc.as_mut_ptr();
        if let Some(q) = t.vbr_quality {
            (*c).flags |= ffi::AV_CODEC_FLAG_QSCALE as i32;
            (*c).global_quality = q;
        }
        if t.encoder == c"flac" && hi_res {
            (*c).bits_per_raw_sample = 24;
        }
        if let Some(l) = level {
            (*c).compression_level = l;
        }
    }
    if global_header {
        enc.set_flags(enc.flags | ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32);
    }
    let mut enc_opts: Option<AVDictionary> = None;
    for (k, v) in t.options {
        enc_opts = Some(match enc_opts.take() {
            None => AVDictionary::new(k, v, 0),
            Some(d) => d.set(k, v, 0),
        });
    }
    let unused = enc.open(enc_opts).map_err(err(ErrorCode::EngineMissing, "open encoder"))?;
    // An option the encoder didn't take would silently fall back to defaults.
    debug_assert!(unused.is_none(), "encoder ignored options: {:?}", t.options);
    Ok(enc)
}

fn encode(
    mut src: Source,
    t: &Target,
    hi_res: bool,
    level: Option<i32>,
    output: Box<dyn Output>,
    prog: &mut Progressor,
) -> Result<String, EngineError> {
    let par = src.ctx.streams()[src.index].codecpar().clone();
    let dec = open_decoder(&par, src.time_base)?;
    let (mut out, write_errors) = open_output(t.muxer, output)?;
    let global_header = out.oformat().flags & ffi::AVFMT_GLOBALHEADER as i32 != 0;
    let enc = open_encoder(t, &dec, hi_res, global_header, level)?;
    {
        let mut st = out.new_stream();
        st.set_codecpar(enc.extract_codecpar());
        st.set_time_base(enc.time_base);
    }
    copy_metadata(&src, &mut out);
    out.write_header(&mut None).map_err(|e| {
        EngineError::new(write_errors.code_or(ErrorCode::IoError), format!("write header: {e}"))
    })?;
    let out_tb = out.streams()[0].time_base;

    let mut p = Pipeline::new(dec, enc)?;
    let in_rate = p.dec.sample_rate as f64;
    while let Some(pkt) = src.ctx.read_packet().map_err(err(ErrorCode::CorruptFile, "read"))? {
        if pkt.stream_index as usize != src.index {
            continue;
        }
        match p.dec.send_packet(Some(&pkt)) {
            Ok(()) => {}
            Err(RsmpegError::DecoderFlushedError) => break,
            Err(_) => continue, // damaged packet
        }
        p.drain_decoder(&mut out, out_tb, &write_errors)?;
        prog.at(p.in_samples as f64 / in_rate);
    }
    // Flush decoder, resampler, FIFO, encoder.
    let _ = p.dec.send_packet(None);
    p.drain_decoder(&mut out, out_tb, &write_errors)?;
    if !p.decoded_any {
        return Err(EngineError::new(ErrorCode::CorruptFile, "no audio could be decoded"));
    }
    check_complete(&src, p.in_samples as f64 / in_rate)?;
    p.resample(None)?;
    p.drain_fifo(true, &mut out, out_tb, &write_errors)?;
    p.enc.send_frame(None).map_err(err(ErrorCode::IoError, "encoder flush"))?;
    p.write_packets(&mut out, out_tb, &write_errors)?;
    out.write_trailer().map_err(|e| {
        EngineError::new(write_errors.code_or(ErrorCode::IoError), format!("write trailer: {e}"))
    })?;
    Ok(format!("encode:{}", t.encoder.to_string_lossy()))
}

pub fn convert(
    input: Box<dyn Input>,
    detected: Detected,
    target_format: Format,
    options: &Options,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    init();
    let src = open_source(input, detected.format)?;
    let par = src.ctx.streams()[src.index].codecpar().clone();
    let hi_res = is_hi_res(&par);
    let t = target(target_format, hi_res).ok_or_else(|| {
        EngineError::new(ErrorCode::UnsupportedFormat, format!("{target_format:?} is not an audio target"))
    })?;
    // SAFETY: duration is a plain field (AV_TIME_BASE units, or AV_NOPTS_VALUE).
    let duration = unsafe { (*src.ctx.as_ptr()).duration };
    let total_s = if duration > 0 { duration as f64 / ffi::AV_TIME_BASE as f64 } else { 0.0 };
    let mut prog = Progressor { total_s, last: 0.0, sink: progress };
    let method = if t.copyable.contains(&par.codec_id) {
        remux(src, &t, output, &mut prog)?;
        "remux".to_owned()
    } else {
        // Bitrates are already the quality choice; only FLAC's effort follows the preset.
        let level = (t.encoder == c"flac").then(|| crate::quality::flac_level(crate::quality::of(options)));
        encode(src, &t, hi_res, level, output, &mut prog)?
    };
    progress_done(&mut prog);
    Ok(Outcome { method, gpu_failed: None })
}

fn progress_done(p: &mut Progressor) {
    p.sink.percent(100.0);
}
