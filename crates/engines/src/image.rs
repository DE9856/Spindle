//! Image conversion: libvips for most formats, the `image` crate for BMP and ICO.
//!
//! - Loads go through the loader for the *detected* format (never libvips's own sniffing),
//!   and untrusted loaders (ImageMagick etc.) are blocked.
//! - EXIF orientation is applied; alpha is flattened onto white for JPEG.
//! - Images over [`MAX_PIXELS`] per frame (or [`MAX_TOTAL_PIXELS`] over all frames) are
//!   refused unless the job sets `allow_large: true`. The check runs on the header, before
//!   any pixels are decoded.

use crate::{EngineError, Input, Options, Outcome, Output, Progress, TrackedOutput, io_code, quality};
use image::{ExtendedColorType, ImageEncoder, ImageFormat, ImageReader};
use rs_vips::enums::{BandFormat, Interpretation};
use rs_vips::voption::{Setter, VOption};
use rs_vips::{Vips, VipsImage, VipsSource, VipsTarget};
use spindle_core::{Detected, ErrorCode, Format};
use std::io::{BufReader, BufWriter, Seek, SeekFrom, Write};
use std::sync::OnceLock;

/// Per-frame pixel cap (100 MP, `CLAUDE.md`).
pub const MAX_PIXELS: u64 = 100_000_000;
/// Cap over all frames of an animation.
pub const MAX_TOTAL_PIXELS: u64 = 1_000_000_000;
/// Largest ICO frame.
const ICO_MAX: i32 = 256;
/// Smaller frames added to ICO output, when smaller than the main frame.
const ICO_EXTRA: [i32; 3] = [16, 32, 48];

fn vips_err(code: ErrorCode, what: &str) -> impl Fn(rs_vips::error::Error) -> EngineError + '_ {
    move |e| EngineError::new(code, format!("{what}: {e}"))
}

/// Start libvips once per process (safe to call from any thread, any number of times).
pub fn init() -> Result<(), EngineError> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| {
        Vips::init("spindle").map_err(|e| format!("libvips init: {e}"))?;
        // SAFETY: plain setters on libvips global state, called after a successful init
        // and before any operation runs.
        unsafe {
            rs_vips::bindings::vips_block_untrusted_set(1);
            for op in [c"VipsForeignLoadMagick", c"VipsForeignSaveMagick"] {
                rs_vips::bindings::vips_operation_block_set(op.as_ptr(), 1);
            }
            // librsvg is flagged untrusted but SVG is in the matrix. Only ever called on
            // content detected as SVG, from a stream (no base path, so no external files).
            rs_vips::bindings::vips_operation_block_set(c"VipsForeignLoadSvg".as_ptr(), 0);
        }
        // One-shot jobs: the operation cache only costs memory.
        Vips::cache_set_max(0);
        Ok(())
    })
    .clone()
    .map_err(|e| EngineError::new(ErrorCode::EngineMissing, e))
}

/// Does the target keep animation?
fn animated_target(target: Format) -> bool {
    matches!(target, Format::Gif | Format::WebP)
}

fn allow_large(options: &Options) -> bool {
    options.get("allow_large").and_then(|v| v.as_bool()).unwrap_or(false)
}

fn check_size(width: u64, frame_height: u64, frames: u64, options: &Options) -> Result<(), EngineError> {
    if allow_large(options) {
        return Ok(());
    }
    let frame = width.saturating_mul(frame_height);
    if frame > MAX_PIXELS {
        return Err(EngineError::new(
            ErrorCode::SafetyRefused,
            format!(
                "{width}x{frame_height} is {} MP (limit {} MP)",
                frame / 1_000_000,
                MAX_PIXELS / 1_000_000
            ),
        ));
    }
    if frame.saturating_mul(frames) > MAX_TOTAL_PIXELS {
        return Err(EngineError::new(
            ErrorCode::SafetyRefused,
            format!("{frames} frames of {width}x{frame_height}"),
        ));
    }
    Ok(())
}

/// Load with libvips using the loader for `format`. `all_frames` keeps every frame of an
/// animation (stacked vertically, libvips style).
fn vips_load(input: Box<dyn Input>, format: Format, all_frames: bool) -> Result<VipsImage, EngineError> {
    let source = VipsSource::new_from_reader(input).map_err(vips_err(ErrorCode::IoError, "open source"))?;
    // Sequential: decode streams top to bottom (about 2x faster for PNG output, less RAM).
    // Images that need rotating are buffered afterwards, see `convert`.
    let opts = VOption::new().set("fail_on", "truncated").set("access", "sequential");
    let opts = if all_frames { opts.set("n", -1) } else { opts };
    let loaded = match format {
        Format::Png => VipsImage::pngload_source_with_opts(&source, opts),
        Format::Jpeg => VipsImage::jpegload_source_with_opts(&source, opts),
        Format::WebP => VipsImage::webpload_source_with_opts(&source, opts),
        Format::Gif => VipsImage::gifload_source_with_opts(&source, opts),
        Format::Tiff => VipsImage::tiffload_source_with_opts(&source, opts),
        Format::Heic | Format::Avif => VipsImage::heifload_source_with_opts(&source, opts),
        Format::Svg => VipsImage::svgload_source_with_opts(&source, opts),
        other => {
            return Err(EngineError::new(
                ErrorCode::UnsupportedFormat,
                format!("no libvips loader for {other:?}"),
            ));
        }
    };
    loaded.map_err(vips_err(ErrorCode::CorruptFile, "load"))
}

/// Load BMP/ICO with the `image` crate (largest ICO frame), as an 8-bit sRGB(A) vips image.
fn crate_load(
    mut input: Box<dyn Input>,
    format: Format,
    options: &Options,
) -> Result<VipsImage, EngineError> {
    let fmt = if format == Format::Ico { ImageFormat::Ico } else { ImageFormat::Bmp };
    let corrupt = |e: image::ImageError| EngineError::new(ErrorCode::CorruptFile, format!("decode: {e}"));
    let (w, h) =
        ImageReader::with_format(BufReader::new(&mut input), fmt).into_dimensions().map_err(corrupt)?;
    check_size(w.into(), h.into(), 1, options)?;
    input.seek(SeekFrom::Start(0)).map_err(|e| EngineError::new(ErrorCode::IoError, e.to_string()))?;
    let mut reader = ImageReader::with_format(BufReader::new(input), fmt);
    let mut limits = image::Limits::default();
    limits.max_alloc = None; // size already capped above
    reader.limits(limits);
    let img = reader.decode().map_err(corrupt)?;
    let (bands, buf) = if img.color().has_alpha() {
        (4, img.into_rgba8().into_raw())
    } else {
        (3, img.into_rgb8().into_raw())
    };
    VipsImage::new_from_memory_copy(&buf, w as i32, h as i32, bands, BandFormat::Uchar)
        .map_err(vips_err(ErrorCode::IoError, "import pixels"))
}

/// Decode fully into memory. Needed before reusing a sequentially loaded image more than once,
/// and before `write_to_memory`: rs-vips 0.7 builds a slice from a NULL pointer if that call
/// fails, so it must only ever see images that are already in memory.
fn in_memory(img: &VipsImage) -> Result<VipsImage, EngineError> {
    img.copy_memory().map_err(vips_err(ErrorCode::CorruptFile, "decode"))
}

/// 8-bit sRGB pixels with `bands` (3 or 4) channels, for the `image` crate encoders.
fn to_rgb8(img: &VipsImage, bands: i32) -> Result<Vec<u8>, EngineError> {
    let e = |what| vips_err(ErrorCode::IoError, what);
    let mut img = img.colourspace(Interpretation::Srgb).map_err(e("to sRGB"))?;
    if img.get_format().map_err(e("format"))? != BandFormat::Uchar {
        img = img.cast(BandFormat::Uchar).map_err(e("cast"))?;
    }
    img = match (img.get_bands(), bands) {
        (3, 4) => img.bandjoin_const(&[255.0]).map_err(e("add alpha"))?,
        (4, 3) => flatten_white(&img)?,
        _ => img,
    };
    Ok(in_memory(&img)?.write_to_memory())
}

fn flatten_white(img: &VipsImage) -> Result<VipsImage, EngineError> {
    img.flatten_with_opts(VOption::new().set("background", &[255.0, 255.0, 255.0][..]))
        .map_err(vips_err(ErrorCode::IoError, "flatten"))
}

fn encode_err(what: &str, e: image::ImageError) -> EngineError {
    let code = match &e {
        image::ImageError::IoError(io) => io_code(io),
        _ => ErrorCode::IoError,
    };
    EngineError::new(code, format!("{what} encode: {e}"))
}

fn save_bmp(img: &VipsImage, output: Box<dyn Output>) -> Result<(), EngineError> {
    let bands = if img.hasalpha() { 4 } else { 3 };
    let pixels = to_rgb8(img, bands)?;
    let color = if bands == 4 { ExtendedColorType::Rgba8 } else { ExtendedColorType::Rgb8 };
    let mut w = BufWriter::new(output);
    image::codecs::bmp::BmpEncoder::new(&mut w)
        .write_image(&pixels, img.get_width() as u32, img.get_height() as u32, color)
        .map_err(|e| encode_err("bmp", e))?;
    w.flush().map_err(|e| EngineError::new(io_code(&e), e.to_string()))
}

/// Multi-size ICO: the image fitted into 256x256 (no upscale), plus 16/32/48 if smaller.
fn save_ico(img: &VipsImage, output: Box<dyn Output>) -> Result<(), EngineError> {
    let img = &in_memory(img)?; // resized several times below
    let e = |what| vips_err(ErrorCode::IoError, what);
    let fit = |size: i32| {
        img.thumbnail_image_with_opts(size, VOption::new().set("height", size).set("size", "down"))
            .map_err(e("resize"))
    };
    let main = fit(ICO_MAX)?;
    let main_size = main.get_width().max(main.get_height());
    let mut frames = Vec::new();
    for size in ICO_EXTRA.into_iter().filter(|s| *s < main_size).chain([main_size]) {
        let frame = if size == main_size { main.clone() } else { fit(size)? };
        let pixels = to_rgb8(&frame, 4)?;
        let f = image::codecs::ico::IcoFrame::as_png(
            &pixels,
            frame.get_width() as u32,
            frame.get_height() as u32,
            ExtendedColorType::Rgba8,
        )
        .map_err(|e| EngineError::new(ErrorCode::IoError, format!("ico frame: {e}")))?;
        frames.push(f);
    }
    let mut w = BufWriter::new(output);
    image::codecs::ico::IcoEncoder::new(&mut w).encode_images(&frames).map_err(|e| encode_err("ico", e))?;
    w.flush().map_err(|e| EngineError::new(io_code(&e), e.to_string()))
}

fn vips_save(
    img: &VipsImage,
    target: Format,
    q: quality::Quality,
    output: Box<dyn Output>,
) -> Result<(), EngineError> {
    let (output, write_errors) = TrackedOutput::new(output);
    let t = VipsTarget::new_to_writer(output).map_err(vips_err(ErrorCode::IoError, "open target"))?;
    // Knobs per preset: `quality.rs` (Fast = the measured phase 1 defaults, `perf.md`).
    let saved = match target {
        Format::Png => {
            img.pngsave_target_with_opts(&t, VOption::new().set("compression", quality::png_compression(q)))
        }
        Format::Jpeg => {
            let (jq, optimize, trellis) = quality::jpeg(q);
            let mut o = VOption::new().set("Q", jq);
            if optimize {
                o = o.set("optimize_coding", true);
            }
            if trellis {
                o = o.set("trellis_quant", true);
            }
            img.jpegsave_target_with_opts(&t, o)
        }
        Format::WebP => {
            let (wq, effort) = quality::webp(q);
            img.webpsave_target_with_opts(&t, VOption::new().set("Q", wq).set("effort", effort))
        }
        Format::Avif => img.heifsave_target_with_opts(
            &t,
            VOption::new().set("compression", "av1").set("effort", quality::avif_effort(q)),
        ),
        Format::Tiff => img.tiffsave_target_with_opts(
            &t,
            VOption::new().set("compression", "deflate").set("predictor", "horizontal"),
        ),
        Format::Gif => img.gifsave_target(&t),
        other => {
            return Err(EngineError::new(
                ErrorCode::UnsupportedFormat,
                format!("no libvips saver for {other:?}"),
            ));
        }
    };
    // Pixels are decoded during the save, so a failure without a write error means the
    // input was corrupt or truncated.
    saved.map_err(|e| EngineError::new(write_errors.code_or(ErrorCode::CorruptFile), format!("save: {e}")))
}

/// Every frame of an animated GIF/WebP as packed 8-bit RGB (transparency flattened on white),
/// for encoding to video (`video.rs`).
pub(crate) struct Animation {
    pub width: i32,
    pub height: i32,
    /// `frames` images of `width * height * 3` bytes, one after another.
    pub rgb: Vec<u8>,
    /// Display time of each frame in milliseconds.
    pub delays_ms: Vec<i32>,
}

/// Browsers show frames with a delay of 10 ms or less for 100 ms; so do we.
const DEFAULT_DELAY_MS: i32 = 100;

pub(crate) fn animation(
    input: Box<dyn Input>,
    format: Format,
    options: &Options,
) -> Result<Animation, EngineError> {
    init()?;
    let img = vips_load(input, format, true)?;
    let frames = img.get_n_pages().max(1);
    let height = img.get_page_height();
    let width = img.get_width();
    check_size(width as u64, height as u64, frames as u64, options)?;
    let img = in_memory(&img)?;
    let delays = img.get_array_int("delay").unwrap_or_default();
    let rgb = to_rgb8(&img, 3)?;
    let delays_ms = (0..frames as usize)
        .map(|i| delays.get(i).copied().filter(|d| *d > 10).unwrap_or(DEFAULT_DELAY_MS))
        .collect();
    if rgb.len() != width as usize * height as usize * 3 * frames as usize {
        return Err(EngineError::new(ErrorCode::CorruptFile, "animation frames have uneven sizes"));
    }
    Ok(Animation { width, height, rgb, delays_ms })
}

pub fn convert(
    input: Box<dyn Input>,
    detected: Detected,
    target: Format,
    options: &Options,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    if target == Format::Pdf {
        return Err(EngineError::new(ErrorCode::EngineMissing, "image -> PDF comes with the PDF engine"));
    }
    init()?;
    let keep_frames = detected.animated && animated_target(target);

    let mut img = match detected.format {
        Format::Bmp | Format::Ico => crate_load(input, detected.format, options)?,
        f => vips_load(input, f, keep_frames)?,
    };
    let frames = if keep_frames { img.get_n_pages().max(1) } else { 1 };
    let frame_height = if keep_frames { img.get_page_height() } else { img.get_height() };
    check_size(img.get_width() as u64, frame_height as u64, frames as u64, options)?;

    let orientation = img.get_int("orientation").unwrap_or(1);
    if !keep_frames && (2..=8).contains(&orientation) {
        // Rotation needs random access: decode into memory first (size is capped above).
        img = in_memory(&img)?;
        img = img.autorot().map_err(vips_err(ErrorCode::CorruptFile, "autorot"))?;
    }
    if target == Format::Jpeg && img.hasalpha() {
        img = flatten_white(&img)?;
    }
    progress.percent(10.0);

    let method = match target {
        Format::Bmp => save_bmp(&img, output).map(|()| "image-rs"),
        Format::Ico => save_ico(&img, output).map(|()| "image-rs"),
        _ => vips_save(&img, target, quality::of(options), output).map(|()| "libvips"),
    }?;
    progress.percent(100.0);
    Ok(Outcome { method: method.to_owned(), gpu_failed: None })
}
