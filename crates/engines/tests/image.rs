//! Image engine: every check re-reads the output (format by magic, dims, pixels), never
//! compares bytes. Test images are generated in code, so no fixtures are needed here.

use rs_vips::VipsImage;
use rs_vips::enums::BandFormat;
use rs_vips::voption::{Setter, VOption};
use spindle_core::{ErrorCode, Format, detect};
use spindle_engines::{EngineError, Options, convert, image::init};
use std::ffi::OsStr;
use std::io::{Cursor, Read, Seek, SeekFrom};

const W: i32 = 64;
const H: i32 = 48;

/// Deterministic RGB gradient.
fn gradient_rgb(w: i32, h: i32) -> Vec<u8> {
    let mut v = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            v.extend_from_slice(&[(x * 4) as u8, (y * 5) as u8, ((x + y) * 2) as u8]);
        }
    }
    v
}

fn vips_rgb(w: i32, h: i32) -> VipsImage {
    init().unwrap();
    VipsImage::new_from_memory_copy(&gradient_rgb(w, h), w, h, 3, BandFormat::Uchar).unwrap()
}

fn png(w: i32, h: i32) -> Vec<u8> {
    vips_rgb(w, h).write_to_buffer(".png").unwrap()
}

/// Run the engine on in-memory bytes; `name` is only a detection hint.
fn run_opts(input: Vec<u8>, name: &str, target: Format, options: &Options) -> Result<Vec<u8>, EngineError> {
    let detected = detect(&input, Some(OsStr::new(name))).expect("input detected");
    let out = tempfile::tempfile().unwrap();
    let mut back = out.try_clone().unwrap();
    convert(Box::new(Cursor::new(input)), detected, target, options, Box::new(out), &mut |_| {})?;
    let mut bytes = Vec::new();
    back.seek(SeekFrom::Start(0)).unwrap();
    back.read_to_end(&mut bytes).unwrap();
    Ok(bytes)
}

fn run(input: Vec<u8>, name: &str, target: Format) -> Result<Vec<u8>, EngineError> {
    run_opts(input, name, target, &Options::new())
}

fn load(bytes: &[u8]) -> VipsImage {
    VipsImage::new_from_buffer(bytes, "").unwrap()
}

#[test]
fn png_to_every_image_target() {
    for target in
        [Format::Jpeg, Format::WebP, Format::Avif, Format::Tiff, Format::Gif, Format::Bmp, Format::Ico]
    {
        let out = run(png(W, H), "a.png", target).unwrap_or_else(|e| panic!("{target:?}: {e}"));
        let d = detect(&out, None).unwrap_or_else(|| panic!("{target:?}: output not detected"));
        assert_eq!(d.format, target);
        if target == Format::Ico {
            let img = image::load_from_memory_with_format(&out, image::ImageFormat::Ico).unwrap();
            assert_eq!((img.width(), img.height()), (W as u32, H as u32), "largest ICO frame");
            continue;
        }
        let img = if target == Format::Bmp {
            let i = image::load_from_memory_with_format(&out, image::ImageFormat::Bmp).unwrap();
            (i.width() as i32, i.height() as i32)
        } else {
            let i = load(&out);
            (i.get_width(), i.get_height())
        };
        assert_eq!(img, (W, H), "{target:?} dims");
    }
}

#[test]
fn lossless_targets_are_pixel_exact() {
    let source = gradient_rgb(W, H);
    for target in [Format::Tiff, Format::Png] {
        let input =
            if target == Format::Png { run(png(W, H), "a.png", Format::Tiff).unwrap() } else { png(W, H) };
        let out = run(input, "x", target).unwrap();
        assert_eq!(load(&out).write_to_memory(), source, "{target:?}");
    }
    let bmp = run(png(W, H), "a.png", Format::Bmp).unwrap();
    let decoded = image::load_from_memory_with_format(&bmp, image::ImageFormat::Bmp).unwrap().into_rgb8();
    assert_eq!(decoded.into_raw(), source, "BMP");
    // And back from BMP through the image-crate loader.
    let png_again = run(bmp, "a.bmp", Format::Png).unwrap();
    assert_eq!(load(&png_again).write_to_memory(), source, "BMP -> PNG");
}

#[test]
fn lossy_output_is_close() {
    let out = run(png(W, H), "a.png", Format::Jpeg).unwrap();
    let (a, b) = (vips_rgb(W, H).avg().unwrap(), load(&out).avg().unwrap());
    assert!((a - b).abs() < 2.0, "mean {a} vs {b}");
}

#[test]
fn exif_orientation_is_applied() {
    let mut img = vips_rgb(40, 20).copy().unwrap();
    img.set_int("orientation", 6).unwrap(); // rotate 90° CW to display
    let jpeg = img.jpegsave_buffer().unwrap();
    let out = run(jpeg, "rotated.jpg", Format::Png).unwrap();
    let img = load(&out);
    assert_eq!((img.get_width(), img.get_height()), (20, 40));
}

#[test]
fn alpha_flattens_to_white_for_jpeg() {
    init().unwrap();
    let transparent = vec![0u8; 8 * 8 * 4];
    let png = VipsImage::new_from_memory_copy(&transparent, 8, 8, 4, BandFormat::Uchar)
        .unwrap()
        .write_to_buffer(".png")
        .unwrap();
    let out = run(png, "t.png", Format::Jpeg).unwrap();
    let px = load(&out).getpoint(4, 4).unwrap();
    assert!(px.iter().all(|v| *v > 250.0), "{px:?}");
}

fn animated_gif(frames: i32) -> Vec<u8> {
    let frames: Vec<_> = (0..frames)
        .map(|i| {
            let px: Vec<u8> =
                std::iter::repeat_n([(i * 80) as u8, 0, 255 - (i * 80) as u8], 32 * 24).flatten().collect();
            VipsImage::new_from_memory_copy(&px, 32, 24, 3, BandFormat::Uchar).unwrap()
        })
        .collect();
    init().unwrap();
    let strip = VipsImage::arrayjoin_with_opts(&frames, VOption::new().set("across", 1)).unwrap();
    let mut strip = strip.copy().unwrap();
    strip.set_int("page-height", 24).unwrap();
    strip.gifsave_buffer().unwrap()
}

#[test]
fn animation_kept_for_gif_and_webp_targets() {
    let gif = animated_gif(3);
    assert!(detect(&gif, None).unwrap().animated);
    let webp = run(gif.clone(), "a.gif", Format::WebP).unwrap();
    assert!(detect(&webp, None).unwrap().animated, "animated WebP");
    let back = VipsImage::new_from_buffer(&webp, "n=-1").unwrap();
    assert_eq!(back.get_n_pages(), 3);
    assert_eq!(back.get_page_height(), 24);

    // Still targets take the first frame.
    let png = run(gif, "a.gif", Format::Png).unwrap();
    let img = load(&png);
    assert_eq!((img.get_width(), img.get_height()), (32, 24));
}

#[test]
fn svg_rasterizes() {
    let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="30"><rect width="40" height="30" fill="red"/></svg>"#;
    let out = run(svg.to_vec(), "a.svg", Format::Png).unwrap();
    let img = load(&out);
    assert_eq!((img.get_width(), img.get_height()), (40, 30));
    assert!(img.getpoint(20, 15).unwrap()[0] > 250.0);
}

#[test]
fn ico_round_trip_has_standard_sizes() {
    let ico = run(png(300, 200), "a.png", Format::Ico).unwrap();
    // ICONDIR: count at bytes 4..6; entries are 16 bytes from 6, width byte 0 = 256.
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let widths: Vec<u32> =
        (0..count).map(|i| ico[6 + 16 * i]).map(|w| if w == 0 { 256 } else { w as u32 }).collect();
    assert_eq!(widths, [16, 32, 48, 256], "fitted into 256, no upscale, plus small sizes");
    let png = run(ico, "a.ico", Format::Png).unwrap();
    assert_eq!(load(&png).get_width(), 256);
}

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

/// A valid 1x1 PNG whose header claims `w` x `h`.
fn png_claiming(w: u32, h: u32) -> Vec<u8> {
    let mut p = png(1, 1);
    p[16..20].copy_from_slice(&w.to_be_bytes());
    p[20..24].copy_from_slice(&h.to_be_bytes());
    let crc = crc32(&p[12..29]);
    p[29..33].copy_from_slice(&crc.to_be_bytes());
    p
}

#[test]
fn huge_images_are_refused_before_decoding() {
    let e = run(png_claiming(20_000, 20_000), "bomb.png", Format::Jpeg).unwrap_err();
    assert_eq!(e.code, ErrorCode::SafetyRefused, "{e}");
    let e = run(png_claiming(100_000, 100_000), "bomb.png", Format::WebP).unwrap_err();
    assert_eq!(e.code, ErrorCode::SafetyRefused, "{e}");
}

#[test]
fn allow_large_lifts_the_cap() {
    // Under the cap in pixels but checks the option path: a claimed-huge image with
    // allow_large proceeds to decoding and then fails as corrupt (the data is 1x1).
    let mut opts = Options::new();
    opts.insert("allow_large".into(), true.into());
    let e = run_opts(png_claiming(20_000, 20_000), "bomb.png", Format::Jpeg, &opts).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "{e}");
}

#[test]
fn truncated_and_corrupt_inputs_are_corrupt_file() {
    let jpeg = vips_rgb(W, H).jpegsave_buffer().unwrap();
    let e = run(jpeg[..jpeg.len() / 2].to_vec(), "half.jpg", Format::Png).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "{e}");

    let p = png(W, H);
    let e = run(p[..p.len() / 2].to_vec(), "half.png", Format::Jpeg).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "{e}");

    let mut garbage = b"\x89PNG\r\n\x1a\n".to_vec();
    garbage.extend_from_slice(&[0xAB; 200]);
    let e = run(garbage, "junk.png", Format::Jpeg).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "{e}");

    let e = run(b"BM\0\0\0\0\0\0\0\0\0\0\0\0\0\0".to_vec(), "junk.bmp", Format::Png).unwrap_err();
    assert_eq!(e.code, ErrorCode::CorruptFile, "{e}");
}

#[test]
fn pdf_target_reports_engine_missing_for_now() {
    assert_eq!(run(png(4, 4), "a.png", Format::Pdf).unwrap_err().code, ErrorCode::EngineMissing);
}
