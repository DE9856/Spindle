//! What this build links, for the About screen (`CLAUDE.md` Desktop app: engines + library
//! versions + licences). FFmpeg, libvips and libarchive report their versions at run time;
//! the libraries inside them are listed with their licences (they ship as shared libraries
//! next to Spindle: LGPL ones can be replaced by the user).

use std::ffi::{CStr, c_char};

pub use spindle_core::versions::Library;

fn text(p: *const c_char) -> String {
    if p.is_null() {
        return "unknown".into();
    }
    // SAFETY: the libraries return static NUL-terminated strings.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().trim().to_owned()
}

/// The engines' libraries, versions read now.
pub fn libraries() -> Vec<Library> {
    // SAFETY: plain getters returning static strings; libvips' needs no init.
    let (ffmpeg, vips, archive) = unsafe {
        (
            text(rsmpeg::ffi::av_version_info()),
            text(rs_vips::bindings::vips_version_string()),
            text(crate::archive::ffi::archive_version_details()),
        )
    };
    let archive = archive.strip_prefix("libarchive ").unwrap_or(&archive).to_owned();
    let part_of = |what: &str| format!("in {what}");
    vec![
        Library {
            name: "FFmpeg",
            version: ffmpeg,
            licence: "LGPL-2.1-or-later",
            source: "https://ffmpeg.org/download.html",
        },
        Library {
            name: "libvips",
            version: vips,
            licence: "LGPL-2.1-or-later",
            source: "https://github.com/libvips/libvips",
        },
        Library {
            name: "libarchive",
            version: archive,
            licence: "BSD-2-Clause",
            source: "https://libarchive.org",
        },
        Library {
            name: "LAME (MP3)",
            version: part_of("FFmpeg"),
            licence: "LGPL-2.0-or-later",
            source: "https://lame.sourceforge.io",
        },
        Library {
            name: "Opus",
            version: part_of("FFmpeg"),
            licence: "BSD-3-Clause",
            source: "https://opus-codec.org",
        },
        Library {
            name: "Vorbis",
            version: part_of("FFmpeg"),
            licence: "BSD-3-Clause",
            source: "https://xiph.org/vorbis",
        },
        Library {
            name: "OpenH264",
            version: part_of("FFmpeg"),
            licence: "BSD-2-Clause (Cisco)",
            source: "https://www.openh264.org",
        },
        Library {
            name: "SVT-AV1",
            version: part_of("FFmpeg"),
            licence: "BSD-3-Clause-Clear",
            source: "https://gitlab.com/AOMediaCodec/SVT-AV1",
        },
        Library {
            name: "dav1d",
            version: part_of("FFmpeg"),
            licence: "BSD-2-Clause",
            source: "https://code.videolan.org/videolan/dav1d",
        },
        Library {
            name: "libheif (HEIC/AVIF)",
            version: part_of("libvips"),
            licence: "LGPL-3.0-or-later",
            source: "https://github.com/strukturag/libheif",
        },
        Library {
            name: "libjpeg-turbo / mozjpeg",
            version: part_of("libvips"),
            licence: "IJG + BSD-3-Clause",
            source: "https://libjpeg-turbo.org",
        },
        Library {
            name: "libwebp",
            version: part_of("libvips"),
            licence: "BSD-3-Clause",
            source: "https://chromium.googlesource.com/webm/libwebp",
        },
        Library {
            name: "librsvg (SVG)",
            version: part_of("libvips"),
            licence: "LGPL-2.1-or-later",
            source: "https://gitlab.gnome.org/GNOME/librsvg",
        },
        Library {
            name: "zlib, zstd, xz, bzip2",
            version: part_of("libarchive"),
            licence: "zlib / BSD / 0BSD / bzip2",
            source: "https://libarchive.org",
        },
        Library {
            name: "SQLite (history)",
            version: "in Spindle".into(),
            licence: "Public domain",
            source: "https://sqlite.org",
        },
    ]
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions_are_read() {
        let libs = super::libraries();
        for name in ["FFmpeg", "libvips", "libarchive"] {
            let l = libs.iter().find(|l| l.name == name).unwrap();
            assert!(
                l.version.chars().next().is_some_and(|c| c.is_ascii_digit() || c == 'n'),
                "{name}: {:?}",
                l.version
            );
        }
        assert!(libs.iter().all(|l| l.source.starts_with("https://")));
    }
}
