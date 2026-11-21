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

use crate::{EngineError, Input, Options, Outcome, Output, Progress, TrackedOutput, WriteErrors};
use khepri_core::{Detected, ErrorCode, Format};
use rsmpeg::avcodec::{AVCodec, AVCodecContext, AVPacket};
use rsmpeg::avfilter::{AVFilter, AVFilterGraph, AVFilterInOut};
use rsmpeg::avformat::{
    AVFormatContextInput, AVFormatContextOutput, AVIOContextContainer, AVIOContextCustom, AVInputFormat,
};
use rsmpeg::avutil::{AVChannelLayout, AVFrame, AVMem, get_sample_fmt_name, ra};
use rsmpeg::error::RsmpegError;
use rsmpeg::ffi;
use std::ffi::{CStr, CString};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};

const IO_BUF: usize = 64 * 1024;
/// Shortfall vs. the declared duration that counts as truncated.
const TRUNCATION_TOLERANCE_S: f64 = 1.0;

fn err(code: ErrorCode, what: &str) -> impl Fn(RsmpegError) -> EngineError + '_ {
    move |e| EngineError::new(code, format!("{what}: {e}"))
}

/// How FFmpeg is built here: shown in About, and lets CI refuse a GPL build for release.
pub fn ffmpeg_license() -> String {
    // SAFETY: returns a static string.
    unsafe { CStr::from_ptr(ffi::avcodec_license()) }.to_string_lossy().into_owned()
}

// ------------------------------------------------------------------------------------------
// I/O
// ------------------------------------------------------------------------------------------

fn seek_to(s: &mut dyn Seek, offset: i64, whence: i32) -> i64 {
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

fn input_io(input: Box<dyn Input>) -> AVIOContextCustom {
    let input = Arc::new(Mutex::new(input));
    let reader = input.clone();
    AVIOContextCustom::alloc_context(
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
            let mut s = input.lock().unwrap_or_else(|p| p.into_inner());
            seek_to(&mut **s, offset, whence)
        })),
    )
}

fn output_io(output: Box<dyn Output>) -> (AVIOContextCustom, WriteErrors) {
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
fn demuxer(f: Format) -> Option<&'static CStr> {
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

// ------------------------------------------------------------------------------------------
// Targets
// ------------------------------------------------------------------------------------------

/// Encoder settings for one audio target.
struct Target {
    muxer: &'static CStr,
    encoder: &'static CStr,
    /// Codec IDs the container accepts as-is (remux).
    copyable: &'static [ffi::AVCodecID],
    bit_rate: i64,
    /// VBR quality (`global_quality` in lambda units), if any.
    vbr_quality: Option<i32>,
    max_channels: i32,
    /// Allowed sample rates (preferred first); empty = keep the source rate.
    rates: &'static [i32],
}

fn target(f: Format, hi_res: bool) -> Option<Target> {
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
        },
        // M4A: FFmpeg's own AAC (LGPL), 192 kbps.
        Format::M4a => Target {
            muxer: c"ipod",
            encoder: c"aac",
            copyable: &[AV_CODEC_ID_AAC, AV_CODEC_ID_ALAC],
            bit_rate: 192_000,
            vbr_quality: None,
            max_channels: 8,
            rates: &[],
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
        },
        Format::Flac => Target {
            muxer: c"flac",
            encoder: c"flac",
            copyable: &[AV_CODEC_ID_FLAC],
            bit_rate: 0,
            vbr_quality: None,
            max_channels: 8,
            rates: &[],
        },
        Format::Wav => Target {
            muxer: c"wav",
            encoder: if hi_res { c"pcm_s24le" } else { c"pcm_s16le" },
            copyable: PCM,
            bit_rate: 0,
            vbr_quality: None,
            max_channels: 8,
            rates: &[],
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
        .io_context(AVIOContextContainer::Custom(input_io(input)))
        .open()
        .map_err(err(ErrorCode::CorruptFile, "open"))?;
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

fn open_output(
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

/// Decoder -> aformat -> encoder.
struct Pipeline {
    dec: AVCodecContext,
    graph: AVFilterGraph,
    enc: AVCodecContext,
    in_samples: i64,
    out_samples: i64,
    decoded_any: bool,
}

fn layout_desc(l: &ffi::AVChannelLayout) -> Result<CString, EngineError> {
    let mut l2 = AVChannelLayout::from_nb_channels(l.nb_channels);
    // Unspecified order ("2 channels"): use the default layout for that count.
    if l.order != ffi::AV_CHANNEL_ORDER_UNSPEC {
        // SAFETY: valid layouts; copy does a deep copy.
        unsafe { ffi::av_channel_layout_copy(l2.as_mut_ptr(), l) };
    }
    l2.describe().map_err(err(ErrorCode::CorruptFile, "channel layout"))
}

fn build_graph(dec: &AVCodecContext, enc: &AVCodecContext) -> Result<AVFilterGraph, EngineError> {
    let e = |what| err(ErrorCode::EngineMissing, what);
    let graph = AVFilterGraph::new();
    let in_fmt = get_sample_fmt_name(dec.sample_fmt)
        .ok_or_else(|| EngineError::new(ErrorCode::CorruptFile, "sample format"))?;
    let args = format!(
        "time_base=1/{r}:sample_rate={r}:sample_fmt={f}:channel_layout={l}",
        r = dec.sample_rate,
        f = in_fmt.to_string_lossy(),
        l = layout_desc(&dec.ch_layout)?.to_string_lossy(),
    );
    let out_fmt = get_sample_fmt_name(enc.sample_fmt).expect("encoder sample format");
    let spec = format!(
        "aformat=sample_fmts={f}:sample_rates={r}:channel_layouts={l}",
        f = out_fmt.to_string_lossy(),
        r = enc.sample_rate,
        l = layout_desc(&enc.ch_layout)?.to_string_lossy(),
    );
    {
        let abuffer = AVFilter::get_by_name(c"abuffer").expect("abuffer");
        let abuffersink = AVFilter::get_by_name(c"abuffersink").expect("abuffersink");
        let args = CString::new(args).expect("no NUL");
        let mut src = graph.create_filter_context(&abuffer, c"in", Some(&args)).map_err(e("abuffer"))?;
        let mut sink = graph.create_filter_context(&abuffersink, c"out", None).map_err(e("abuffersink"))?;
        let outputs = AVFilterInOut::new(c"in", &mut src, 0);
        let inputs = AVFilterInOut::new(c"out", &mut sink, 0);
        let spec = CString::new(spec).expect("no NUL");
        graph.parse_ptr(&spec, Some(inputs), Some(outputs)).map_err(e("filter graph"))?;
    }
    graph.config().map_err(e("filter config"))?;
    let codec = enc.codec();
    let fixed = enc.frame_size > 0 && codec.capabilities & ffi::AV_CODEC_CAP_VARIABLE_FRAME_SIZE as i32 == 0;
    if fixed {
        graph.get_filter(c"out").expect("sink").buffersink_set_frame_size(enc.frame_size as u32);
    }
    Ok(graph)
}

impl Pipeline {
    /// Pull filtered frames, encode them, write the packets.
    fn drain_filter(
        &mut self,
        out: &mut AVFormatContextOutput,
        out_tb: ffi::AVRational,
        w: &WriteErrors,
    ) -> Result<(), EngineError> {
        loop {
            let frame = graph_sink(&self.graph).buffersink_get_frame(None);
            let mut frame = match frame {
                Ok(f) => f,
                Err(RsmpegError::BufferSinkDrainError | RsmpegError::BufferSinkEofError) => return Ok(()),
                Err(e) => return Err(EngineError::new(ErrorCode::CorruptFile, format!("filter: {e}"))),
            };
            frame.set_pts(self.out_samples);
            self.out_samples += frame.nb_samples as i64;
            self.enc.send_frame(Some(&frame)).map_err(err(ErrorCode::IoError, "encode"))?;
            self.write_packets(out, out_tb, w)?;
        }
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
                Err(e) => return Err(EngineError::new(ErrorCode::IoError, format!("encode: {e}"))),
            };
            pkt.rescale_ts(self.enc.time_base, out_tb);
            pkt.set_stream_index(0);
            out.interleaved_write_frame(&mut pkt)
                .map_err(|e| EngineError::new(w.code_or(ErrorCode::IoError), format!("write: {e}")))?;
        }
    }

    /// Decoded frames -> filter -> encoder.
    fn drain_decoder(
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
            frame.set_pts(self.in_samples);
            self.in_samples += frame.nb_samples as i64;
            graph_src(&self.graph)
                .buffersrc_add_frame(Some(frame), None)
                .map_err(err(ErrorCode::CorruptFile, "filter input"))?;
            self.drain_filter(out, out_tb, w)?;
        }
    }
}

fn graph_src(g: &AVFilterGraph) -> rsmpeg::avfilter::AVFilterContextMut<'_> {
    g.get_filter(c"in").expect("abuffer exists")
}
fn graph_sink(g: &AVFilterGraph) -> rsmpeg::avfilter::AVFilterContextMut<'_> {
    g.get_filter(c"out").expect("abuffersink exists")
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

fn encode(
    mut src: Source,
    t: &Target,
    hi_res: bool,
    output: Box<dyn Output>,
    prog: &mut Progressor,
) -> Result<String, EngineError> {
    // Decoder
    let par = src.ctx.streams()[src.index].codecpar().clone();
    let dec_codec = AVCodec::find_decoder(par.codec_id).ok_or_else(|| {
        EngineError::new(ErrorCode::EngineMissing, format!("no decoder for codec {}", par.codec_id))
    })?;
    let mut dec = AVCodecContext::new(&dec_codec);
    dec.apply_codecpar(&par).map_err(err(ErrorCode::CorruptFile, "decoder params"))?;
    dec.set_pkt_timebase(src.time_base);
    dec.open(None).map_err(err(ErrorCode::CorruptFile, "open decoder"))?;
    if dec.sample_rate <= 0 || dec.ch_layout.nb_channels <= 0 {
        return Err(EngineError::new(ErrorCode::CorruptFile, "no sample rate / channels"));
    }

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
    }

    let (mut out, write_errors) = open_output(t.muxer, output)?;
    if out.oformat().flags & ffi::AVFMT_GLOBALHEADER as i32 != 0 {
        enc.set_flags(enc.flags | ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32);
    }
    enc.open(None).map_err(err(ErrorCode::EngineMissing, "open encoder"))?;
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

    let graph = build_graph(&dec, &enc)?;
    let mut p = Pipeline { dec, graph, enc, in_samples: 0, out_samples: 0, decoded_any: false };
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
    // Flush decoder, filter, encoder.
    let _ = p.dec.send_packet(None);
    p.drain_decoder(&mut out, out_tb, &write_errors)?;
    if !p.decoded_any {
        return Err(EngineError::new(ErrorCode::CorruptFile, "no audio could be decoded"));
    }
    check_complete(&src, p.in_samples as f64 / in_rate)?;
    graph_src(&p.graph)
        .buffersrc_add_frame(None, None)
        .map_err(err(ErrorCode::CorruptFile, "filter flush"))?;
    p.drain_filter(&mut out, out_tb, &write_errors)?;
    p.enc.send_frame(None).map_err(err(ErrorCode::IoError, "encoder flush"))?;
    p.write_packets(&mut out, out_tb, &write_errors)?;
    out.write_trailer().map_err(|e| {
        EngineError::new(write_errors.code_or(ErrorCode::IoError), format!("write trailer: {e}"))
    })?;
    Ok(format!("encode:{}", t.encoder.to_string_lossy()))
}

/// Once per process: FFmpeg logs only errors (warnings about damaged packets would flood
/// stderr). Routing into Khepri's own log comes with the helper.
fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: sets a global integer.
    ONCE.call_once(|| unsafe { ffi::av_log_set_level(ffi::AV_LOG_ERROR as i32) });
}

pub fn convert(
    input: Box<dyn Input>,
    detected: Detected,
    target_format: Format,
    _options: &Options,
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
        encode(src, &t, hi_res, output, &mut prog)?
    };
    progress_done(&mut prog);
    Ok(Outcome { method })
}

fn progress_done(p: &mut Progressor) {
    p.sink.percent(100.0);
}
