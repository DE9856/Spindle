//! Quality presets -> encoder knobs, in one place (`CLAUDE.md` / PLAN.md step 6). `Fast` is
//! the measured defaults from phase 1; `Balanced` and `Smallest` trade time for size at the
//! same visual quality. Bitrate targets (video bits per pixel, audio kbps) don't change:
//! sizes stay predictable and the free-space estimate holds; GPU encoders in bitrate mode get
//! better quality at the same size instead. Values measured and approved by the user
//! 2026-11-30 (`.project-memory/perf.md`, phase 5 step 6; bench `tests/perf` phase6).

use crate::Options;
pub use spindle_core::settings::Quality;
use std::ffi::CStr;

/// The job's preset (`options.quality`, which the helper always fills); `Fast` if absent.
pub fn of(options: &Options) -> Quality {
    Quality::of(options).unwrap_or_default()
}

/// libvips PNG `compression` (zlib level; time is mostly filtering, `perf.md`).
pub fn png_compression(q: Quality) -> i32 {
    match q {
        Quality::Fast => 2,
        Quality::Balanced => 6,
        Quality::Smallest => 9,
    }
}

/// libvips JPEG: (`Q`, `optimize_coding`, `trellis_quant`). Every preset keeps q90 (user
/// 2026-11-30: presets trade time for size, never visible quality; q85 was -63% but softer).
/// Trellis needs mozjpeg (libvips ignores it with plain libjpeg-turbo).
pub fn jpeg(q: Quality) -> (i32, bool, bool) {
    match q {
        Quality::Fast => (90, false, false),
        Quality::Balanced => (90, true, false),
        Quality::Smallest => (90, true, true),
    }
}

/// libvips WebP: (`Q`, `effort`).
pub fn webp(q: Quality) -> (i32, i32) {
    match q {
        Quality::Fast => (85, 2),
        Quality::Balanced => (85, 4),
        Quality::Smallest => (85, 6),
    }
}

/// libvips AVIF (heifsave, AV1) `effort`.
pub fn avif_effort(q: Quality) -> i32 {
    match q {
        Quality::Fast => 3,
        Quality::Balanced => 4,
        // 6 and 7 took 2-4x as long for nothing (7 came out bigger), `perf.md`.
        Quality::Smallest => 5,
    }
}

/// SVT-AV1 `preset` (CPU AV1 for WebM; lower = slower, smaller).
pub fn svt_preset(q: Quality) -> &'static CStr {
    match q {
        Quality::Fast => c"8",
        Quality::Balanced => c"6",
        Quality::Smallest => c"4",
    }
}

/// GPU encoder private option (name, value) per vendor API.
pub fn gpu_preset(api: GpuApi, q: Quality) -> Option<(&'static CStr, &'static CStr)> {
    Some(match (api, q) {
        (GpuApi::Nvenc, Quality::Fast) => (c"preset", c"p4"),
        (GpuApi::Nvenc, Quality::Balanced) => (c"preset", c"p5"),
        (GpuApi::Nvenc, Quality::Smallest) => (c"preset", c"p7"),
        (GpuApi::Qsv, Quality::Fast) => (c"preset", c"medium"),
        (GpuApi::Qsv, Quality::Balanced) => (c"preset", c"slow"),
        (GpuApi::Qsv, Quality::Smallest) => (c"preset", c"veryslow"),
        (GpuApi::Amf, Quality::Fast) => (c"quality", c"balanced"),
        (GpuApi::Amf, _) => (c"quality", c"quality"),
        // VAAPI: driver defaults (no portable knob).
        (GpuApi::Vaapi, _) => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuApi {
    Nvenc,
    Qsv,
    Amf,
    Vaapi,
}

/// FLAC `compression_level` (lossless: only size and time change).
pub fn flac_level(q: Quality) -> i32 {
    match q {
        Quality::Fast | Quality::Balanced => 5,
        Quality::Smallest => 8,
    }
}

/// Archive levels: (deflate for ZIP/gzip, LZMA2 for 7z, zstd).
pub fn archive_levels(q: Quality) -> (u32, u32, u32) {
    match q {
        Quality::Fast => (5, 3, 3),
        Quality::Balanced => (6, 5, 9),
        Quality::Smallest => (9, 9, 19),
    }
}

/// The deflate level actually used (ZIP, tar.gz). zlib-ng (Fedora's zlib) makes bigger
/// files at 9 than at 6 (80 MB logs: 21.05 vs 20.17 MB, `perf.md`), so Smallest stops at 6
/// there; stock zlib keeps 9.
pub fn deflate_level(q: Quality, zlib_ng: bool) -> u32 {
    let level = archive_levels(q).0;
    if zlib_ng { level.min(6) } else { level }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fast is exactly what the engines did before presets (phase 1 measurements).
    #[test]
    fn fast_is_the_old_defaults() {
        let f = Quality::Fast;
        assert_eq!(
            (png_compression(f), jpeg(f), webp(f), avif_effort(f)),
            (2, (90, false, false), (85, 2), 3)
        );
        assert_eq!(svt_preset(f), c"8");
        assert_eq!(gpu_preset(GpuApi::Nvenc, f), Some((c"preset", c"p4")));
        assert_eq!(gpu_preset(GpuApi::Qsv, f), Some((c"preset", c"medium")));
        assert_eq!(gpu_preset(GpuApi::Amf, f), Some((c"quality", c"balanced")));
        assert_eq!(gpu_preset(GpuApi::Vaapi, f), None);
        assert_eq!((flac_level(f), archive_levels(f)), (5, (5, 3, 3)));
        assert_eq!(of(&Options::new()), Quality::Fast);
    }

    /// Each step spends at least as much effort as the one before.
    #[test]
    fn presets_never_get_cheaper() {
        for w in Quality::ALL.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(png_compression(a) <= png_compression(b));
            assert!(webp(a).1 <= webp(b).1 && avif_effort(a) <= avif_effort(b));
            let svt = |q| svt_preset(q).to_str().unwrap().parse::<u32>().unwrap();
            assert!(svt(a) >= svt(b), "lower SVT preset = more effort");
            assert!(flac_level(a) <= flac_level(b));
            let (x, y) = (archive_levels(a), archive_levels(b));
            assert!(x.0 <= y.0 && x.1 <= y.1 && x.2 <= y.2);
            for ng in [false, true] {
                assert!(deflate_level(a, ng) <= deflate_level(b, ng));
            }
        }
    }

    /// zlib-ng: Smallest = Balanced (its level 9 loses to 6); stock zlib keeps 9.
    #[test]
    fn zlib_ng_caps_deflate_at_6() {
        let levels = |ng| Quality::ALL.map(|q| deflate_level(q, ng));
        assert_eq!(levels(false), [5, 6, 9]);
        assert_eq!(levels(true), [5, 6, 6]);
    }
}
