//! File formats and magic-byte detection.
//!
//! Detection looks at file *content*. The file name is used only in two cases:
//! - text formats with no magic (CSV, Markdown, TXT), when the content looks like text;
//! - telling apart formats that share one container (ASF -> WMA/WMV, MP4 family -> M4A,
//!   ZIP -> DOCX/XLSX/PPTX, OLE2 -> XLS). The content always picks the container first,
//!   so a renamed `.jpg` that is really a PNG is still detected as PNG.

use serde::{Deserialize, Serialize};
use std::ffi::OsStr;

/// How many leading bytes [`detect`] wants. ISO 9660 puts its signature at 32 769.
pub const DETECT_HEAD_LEN: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Image,
    Audio,
    Video,
    Document,
    Archive,
}

macro_rules! formats {
    ($($v:ident => $ext:literal, $cat:ident, [$($alias:literal),*], $mime:literal;)*) => {
        /// On the wire a format is its canonical extension (`"jpg"`, `"webp"`, `"7z"`);
        /// aliases such as `"jpeg"` are accepted when reading.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum Format { $($v),* }

        impl Format {
            pub const ALL: &'static [Format] = &[$(Format::$v),*];

            /// Canonical extension for output files (no dot, lowercase).
            pub fn ext(self) -> &'static str { match self { $(Format::$v => $ext),* } }

            pub fn category(self) -> Category { match self { $(Format::$v => Category::$cat),* } }

            /// Primary MIME type.
            pub fn mime(self) -> &'static str { match self { $(Format::$v => $mime),* } }

            /// Every file extension of the format: the canonical one first, then aliases
            /// (some are double, like `tar.gz`).
            pub fn extensions(self) -> &'static [&'static str] {
                match self { $(Format::$v => &[$ext $(, $alias)*]),* }
            }

            /// Parse a user-supplied target such as `jpg`, `JPEG`, `.webp`.
            pub fn from_name(s: &str) -> Option<Format> {
                let s = s.trim().trim_start_matches('.').to_ascii_lowercase();
                $( if s == $ext $(|| s == $alias)* { return Some(Format::$v); } )*
                None
            }
        }
    };
}

formats! {
    // images
    Png  => "png",  Image, [], "image/png";
    Jpeg => "jpg",  Image, ["jpeg", "jpe", "jfif"], "image/jpeg";
    WebP => "webp", Image, [], "image/webp";
    Bmp  => "bmp",  Image, ["dib"], "image/bmp";
    Gif  => "gif",  Image, [], "image/gif";
    Tiff => "tiff", Image, ["tif"], "image/tiff";
    Ico  => "ico",  Image, [], "image/vnd.microsoft.icon";
    Heic => "heic", Image, ["heif", "hif"], "image/heic";
    Avif => "avif", Image, [], "image/avif";
    Svg  => "svg",  Image, [], "image/svg+xml";
    // audio
    Mp3  => "mp3",  Audio, [], "audio/mpeg";
    Wav  => "wav",  Audio, [], "audio/wav";
    Flac => "flac", Audio, [], "audio/flac";
    Ogg  => "ogg",  Audio, ["oga"], "audio/ogg";
    M4a  => "m4a",  Audio, [], "audio/mp4";
    Aac  => "aac",  Audio, [], "audio/aac";
    Opus => "opus", Audio, [], "audio/opus";
    Wma  => "wma",  Audio, [], "audio/x-ms-wma";
    Aiff => "aiff", Audio, ["aif", "aifc"], "audio/aiff";
    // video
    Mp4  => "mp4",  Video, [], "video/mp4";
    Mkv  => "mkv",  Video, [], "video/x-matroska";
    Mov  => "mov",  Video, ["qt"], "video/quicktime";
    Avi  => "avi",  Video, [], "video/x-msvideo";
    WebM => "webm", Video, [], "video/webm";
    Wmv  => "wmv",  Video, ["asf"], "video/x-ms-wmv";
    Flv  => "flv",  Video, [], "video/x-flv";
    M4v  => "m4v",  Video, [], "video/x-m4v";
    Ts   => "ts",   Video, ["mts", "m2ts"], "video/mp2t";
    ThreeGp => "3gp", Video, ["3g2"], "video/3gpp";
    // documents
    Pdf  => "pdf",  Document, [], "application/pdf";
    Csv  => "csv",  Document, [], "text/csv";
    Md   => "md",   Document, ["markdown"], "text/markdown";
    Txt  => "txt",  Document, ["text"], "text/plain";
    Html => "html", Document, ["htm"], "text/html";
    Xlsx => "xlsx", Document, [], "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
    Xls  => "xls",  Document, [], "application/vnd.ms-excel";
    Ods  => "ods",  Document, [], "application/vnd.oasis.opendocument.spreadsheet";
    Docx => "docx", Document, [], "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    Odt  => "odt",  Document, [], "application/vnd.oasis.opendocument.text";
    Rtf  => "rtf",  Document, [], "application/rtf";
    Pptx => "pptx", Document, [], "application/vnd.openxmlformats-officedocument.presentationml.presentation";
    Odp  => "odp",  Document, [], "application/vnd.oasis.opendocument.presentation";
    // archives (extract). Compressed streams usually wrap a TAR; libarchive handles both.
    Zip  => "zip",  Archive, [], "application/zip";
    SevenZ => "7z", Archive, [], "application/x-7z-compressed";
    Rar  => "rar",  Archive, [], "application/vnd.rar";
    Tar  => "tar",  Archive, [], "application/x-tar";
    Gzip => "gz",   Archive, ["tgz", "tar.gz"], "application/gzip";
    Bzip2 => "bz2", Archive, ["tbz2", "tar.bz2"], "application/x-bzip2";
    Xz   => "xz",   Archive, ["txz", "tar.xz"], "application/x-xz";
    Zstd => "zst",  Archive, ["tzst", "tar.zst"], "application/zstd";
    Iso  => "iso",  Archive, [], "application/x-iso9660-image";
    Cab  => "cab",  Archive, [], "application/vnd.ms-cab-compressed";
}

impl Serialize for Format {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.ext())
    }
}

impl<'de> Deserialize<'de> for Format {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        Format::from_name(&s).ok_or_else(|| serde::de::Error::custom(format!("unknown format `{s}`")))
    }
}

/// MIME aliases that file managers report besides each format's primary type.
pub const MIME_ALIASES: &[(&str, Format)] = &[
    ("image/jpg", Format::Jpeg),
    ("image/pjpeg", Format::Jpeg),
    ("image/x-ms-bmp", Format::Bmp),
    ("image/x-bmp", Format::Bmp),
    ("image/x-icon", Format::Ico),
    ("image/heif", Format::Heic),
    ("audio/x-wav", Format::Wav),
    ("audio/vnd.wave", Format::Wav),
    ("audio/x-flac", Format::Flac),
    ("audio/x-vorbis+ogg", Format::Ogg),
    ("audio/vorbis", Format::Ogg),
    ("audio/x-opus+ogg", Format::Opus),
    ("audio/x-m4a", Format::M4a),
    ("audio/m4a", Format::M4a),
    ("audio/x-aac", Format::Aac),
    ("audio/x-aiff", Format::Aiff),
    ("audio/mp3", Format::Mp3),
    ("audio/x-mp3", Format::Mp3),
    ("video/x-ms-asf", Format::Wmv),
    ("video/x-matroska-3d", Format::Mkv),
    ("video/3gpp2", Format::ThreeGp),
    ("application/x-zip-compressed", Format::Zip),
    ("application/x-rar-compressed", Format::Rar),
    ("application/x-rar", Format::Rar),
    ("application/x-gzip", Format::Gzip),
    ("application/x-compressed-tar", Format::Gzip),
    ("application/x-bzip-compressed-tar", Format::Bzip2),
    ("application/x-xz-compressed-tar", Format::Xz),
    ("application/x-zstd-compressed-tar", Format::Zstd),
    ("application/x-cd-image", Format::Iso),
    ("text/x-markdown", Format::Md),
    ("text/x-csv", Format::Csv),
    ("text/x-comma-separated-values", Format::Csv),
    ("application/csv", Format::Csv),
    ("application/x-msexcel", Format::Xls),
];

impl Format {
    /// Look up a MIME type (as GNOME Files reports it), including common aliases.
    pub fn from_mime(mime: &str) -> Option<Format> {
        let m = mime.trim().to_ascii_lowercase();
        MIME_ALIASES
            .iter()
            .find(|(a, _)| *a == m)
            .map(|(_, f)| *f)
            .or_else(|| Format::ALL.iter().copied().find(|f| f.mime() == m))
    }
}

/// What detection found. `animated` is only ever true for GIF / WebP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Detected {
    pub format: Format,
    pub animated: bool,
}

impl Detected {
    fn still(format: Format) -> Option<Detected> {
        Some(Detected { format, animated: false })
    }
}

/// Detect a format from the first bytes of a file (pass up to [`DETECT_HEAD_LEN`]).
/// `file_name` is only a hint; see the module docs for when it is used.
pub fn detect(head: &[u8], file_name: Option<&OsStr>) -> Option<Detected> {
    use Format::*;
    let ext = file_name.and_then(ext_lower);
    let ext = ext.as_deref();
    let h = head;

    if h.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Detected::still(Png);
    }
    if h.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Detected::still(Jpeg);
    }
    if h.starts_with(b"GIF87a") || h.starts_with(b"GIF89a") {
        return Some(Detected { format: Gif, animated: gif_frames(h) >= 2 });
    }
    if h.len() >= 12 && &h[0..4] == b"RIFF" {
        match &h[8..12] {
            b"WEBP" => {
                // VP8X extended header: flags byte at 20, bit 1 = animation.
                let animated = h.len() > 20 && &h[12..16] == b"VP8X" && h[20] & 0x02 != 0;
                return Some(Detected { format: WebP, animated });
            }
            b"WAVE" => return Detected::still(Wav),
            b"AVI " => return Detected::still(Avi),
            _ => {}
        }
    }
    if h.len() >= 12 && &h[0..4] == b"FORM" && (&h[8..12] == b"AIFF" || &h[8..12] == b"AIFC") {
        return Detected::still(Aiff);
    }
    if h.len() >= 12 && &h[4..8] == b"ftyp" {
        return Detected::still(iso_bmff(h, ext));
    }
    if h.len() >= 8 && matches!(&h[4..8], b"moov" | b"mdat" | b"wide") {
        return Detected::still(Mov); // pre-ftyp QuickTime
    }
    if h.starts_with(b"BM") && h.len() >= 14 {
        return Detected::still(Bmp);
    }
    if h.starts_with(b"II*\0") || h.starts_with(b"MM\0*") {
        return Detected::still(Tiff);
    }
    // ICO: reserved 0, type 1, count >= 1.
    if h.len() >= 6 && h[0..4] == [0, 0, 1, 0] && (h[4] != 0 || h[5] != 0) {
        return Detected::still(Ico);
    }
    if h.starts_with(b"%PDF-") {
        return Detected::still(Pdf);
    }
    if h.starts_with(b"fLaC") {
        return Detected::still(Flac);
    }
    if h.starts_with(b"OggS") {
        return ogg(h).and_then(Detected::still);
    }
    if h.starts_with(&ASF_GUID) {
        return Detected::still(if ext == Some("wma") { Wma } else { Wmv });
    }
    if h.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Detected::still(if ebml_doctype(h) == Some(&b"webm"[..]) { WebM } else { Mkv });
    }
    if h.starts_with(b"FLV\x01") {
        return Detected::still(Flv);
    }
    if is_mpeg_ts(h) {
        return Detected::still(Ts);
    }
    if h.starts_with(b"ID3") || is_mpeg_audio_sync(h) {
        return mpeg_audio(h).and_then(Detected::still);
    }
    // archives
    if h.starts_with(b"PK\x03\x04") || h.starts_with(b"PK\x05\x06") || h.starts_with(b"PK\x07\x08") {
        return Detected::still(zip_family(h, ext));
    }
    if h.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        return Detected::still(SevenZ);
    }
    if h.starts_with(b"Rar!\x1a\x07\x00") || h.starts_with(b"Rar!\x1a\x07\x01\x00") {
        return Detected::still(Rar);
    }
    if h.starts_with(&[0x1F, 0x8B]) {
        return Detected::still(Gzip);
    }
    if h.starts_with(b"BZh") && h.len() >= 4 && (b'1'..=b'9').contains(&h[3]) {
        return Detected::still(Bzip2);
    }
    if h.starts_with(&[0xFD, b'7', b'z', b'X', b'Z', 0x00]) {
        return Detected::still(Xz);
    }
    if h.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Detected::still(Zstd);
    }
    if h.starts_with(b"MSCF\0\0\0\0") {
        return Detected::still(Cab);
    }
    if h.len() >= 262 && &h[257..262] == b"ustar" {
        return Detected::still(Tar);
    }
    if h.len() >= 32774 && &h[32769..32774] == b"CD001" {
        return Detected::still(Iso);
    }
    if h.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
        // OLE2 compound file: XLS, DOC, PPT, MSI... only XLS is in the matrix. A
        // password-protected DOCX/XLSX/PPTX is also OLE2 (an encrypted package inside):
        // keep its format so the engine can say `password_required`, not "unrecognised".
        return match ext {
            Some("xls") => Detected::still(Xls),
            Some("xlsx") => Detected::still(Xlsx),
            Some("docx") => Detected::still(Docx),
            Some("pptx") => Detected::still(Pptx),
            _ => None,
        };
    }
    if h.starts_with(b"{\\rtf") {
        return Detected::still(Rtf);
    }
    text(h, ext).and_then(Detected::still)
}

/// Lowercase last extension of a file name, e.g. `Photo.JPG` -> `jpg`.
fn ext_lower(name: &OsStr) -> Option<String> {
    let bytes = name.as_encoded_bytes();
    let dot = bytes.iter().rposition(|&b| b == b'.')?;
    let ext = std::str::from_utf8(&bytes[dot + 1..]).ok()?;
    (!ext.is_empty()).then(|| ext.to_ascii_lowercase())
}

const ASF_GUID: [u8; 16] =
    [0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C];

/// ISO base media file (`ftyp` box): HEIC, AVIF, MP4, M4A, M4V, MOV, 3GP.
fn iso_bmff(h: &[u8], ext: Option<&str>) -> Format {
    use Format::*;
    let major = &h[8..12];
    let box_len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
    let end = box_len.min(h.len());
    let compatible: &[[u8; 4]] = h.get(16..end).unwrap_or(&[]).as_chunks::<4>().0;
    let has = |b: &[u8; 4]| major == b || compatible.contains(b);

    if has(b"avif") || has(b"avis") {
        return Avif;
    }
    if matches!(major, b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"mif1" | b"msf1") {
        return Heic;
    }
    match major {
        b"qt  " => Mov,
        b"M4A " | b"M4B " => M4a,
        b"M4V " | b"M4VH" | b"M4VP" => M4v,
        m if m.starts_with(b"3g") => ThreeGp,
        // Generic brands (isom, mp41, mp42...): an audio-only MP4 named .m4a is M4A.
        _ => match ext {
            Some("m4a") => M4a,
            Some("m4v") => M4v,
            _ => Mp4,
        },
    }
}

/// Count GIF image descriptors in the buffer, stopping at 2.
fn gif_frames(h: &[u8]) -> u32 {
    if h.len() < 13 {
        return 0;
    }
    let mut i = 13;
    if h[10] & 0x80 != 0 {
        i += 3 * (1usize << ((h[10] & 0x07) + 1)); // global colour table
    }
    let skip_sub_blocks = |mut i: usize| -> Option<usize> {
        loop {
            let n = *h.get(i)? as usize;
            i += 1;
            if n == 0 {
                return Some(i);
            }
            i += n;
        }
    };
    let mut frames = 0;
    while let Some(&b) = h.get(i) {
        match b {
            0x21 => match skip_sub_blocks(i + 2) {
                Some(n) => i = n,
                None => break,
            },
            0x2C => {
                frames += 1;
                if frames >= 2 {
                    break;
                }
                let Some(&flags) = h.get(i + 9) else { break };
                i += 10;
                if flags & 0x80 != 0 {
                    i += 3 * (1usize << ((flags & 0x07) + 1));
                }
                match skip_sub_blocks(i + 1) {
                    Some(n) => i = n,
                    None => break,
                }
            }
            _ => break, // trailer or garbage
        }
    }
    frames
}

/// First Ogg page: look at the first packet to tell Vorbis from Opus.
fn ogg(h: &[u8]) -> Option<Format> {
    let segs = *h.get(26)? as usize;
    let packet = h.get(27 + segs..)?;
    if packet.starts_with(b"\x01vorbis") {
        Some(Format::Ogg)
    } else if packet.starts_with(b"OpusHead") {
        Some(Format::Opus)
    } else if packet.starts_with(b"\x7fFLAC") {
        Some(Format::Flac)
    } else {
        None // Theora, Speex...: not in the matrix
    }
}

/// Matroska DocType (`0x4282`) from the EBML header.
fn ebml_doctype(h: &[u8]) -> Option<&[u8]> {
    let window = &h[..h.len().min(64)];
    let pos = window.windows(2).position(|w| w == [0x42, 0x82])?;
    let size_byte = *h.get(pos + 2)?;
    if size_byte & 0x80 == 0 {
        return None; // only 1-byte vint sizes in practice
    }
    let len = (size_byte & 0x7F) as usize;
    h.get(pos + 3..pos + 3 + len)
}

fn is_mpeg_ts(h: &[u8]) -> bool {
    let at = |stride: usize, off: usize| (0..3).all(|k| h.get(off + k * stride) == Some(&0x47));
    at(188, 0) || at(192, 4)
}

/// A plausible MPEG audio frame header: Layer II/III (MP3/MP2) or ADTS (AAC).
/// Layer I is excluded on purpose: `FF FE` is also the UTF-16 BOM.
fn is_mpeg_audio_sync(h: &[u8]) -> bool {
    let [0xFF, b1, b2, ..] = *h else { return false };
    if b1 & 0xF6 == 0xF0 {
        return (b2 >> 2) & 0x0F < 13; // ADTS sampling-frequency index
    }
    let version_ok = (b1 >> 3) & 0x03 != 0x01;
    let layer_ok = matches!((b1 >> 1) & 0x03, 0x01 | 0x02);
    let bitrate_ok = b2 >> 4 != 0x0F;
    let rate_ok = (b2 >> 2) & 0x03 != 0x03;
    b1 & 0xE0 == 0xE0 && version_ok && layer_ok && bitrate_ok && rate_ok
}

fn mpeg_audio(h: &[u8]) -> Option<Format> {
    let mut frame = h;
    if h.starts_with(b"ID3") {
        if h.len() < 10 {
            return Some(Format::Mp3);
        }
        let size = h[6..10].iter().fold(0usize, |acc, &b| (acc << 7) | (b & 0x7F) as usize);
        match h.get(10 + size..) {
            Some(rest) if rest.len() >= 3 => frame = rest,
            _ => return Some(Format::Mp3), // tag runs past the buffer; MP3 is by far the usual case
        }
    }
    if !is_mpeg_audio_sync(frame) {
        // An ID3 tag alone is strong evidence; bare garbage is not.
        return h.starts_with(b"ID3").then_some(Format::Mp3);
    }
    // Layer bits 00 = ADTS (AAC); 01/10/11 = MPEG layer III/II/I.
    Some(if frame[1] & 0x06 == 0 { Format::Aac } else { Format::Mp3 })
}

/// ZIP or a ZIP-based document format.
fn zip_family(h: &[u8], ext: Option<&str>) -> Format {
    use Format::*;
    // ODF: first entry is an uncompressed `mimetype` file.
    if h.len() > 38 && &h[30..38] == b"mimetype" {
        let rest = &h[38..h.len().min(38 + 80)];
        let odf = [
            (&b"application/vnd.oasis.opendocument.spreadsheet"[..], Ods),
            (b"application/vnd.oasis.opendocument.text", Odt),
            (b"application/vnd.oasis.opendocument.presentation", Odp),
        ];
        for (mime, f) in odf {
            if rest.starts_with(mime) && !rest[mime.len()..].first().is_some_and(|c| *c == b'-') {
                return f;
            }
        }
    }
    // OOXML: look for part names in the local headers we have.
    let window = &h[..h.len().min(8192)];
    let contains = |needle: &[u8]| window.windows(needle.len()).any(|w| w == needle);
    if contains(b"word/") {
        return Docx;
    }
    if contains(b"xl/") {
        return Xlsx;
    }
    if contains(b"ppt/") {
        return Pptx;
    }
    if contains(b"[Content_Types].xml") {
        match ext {
            Some("docx") => return Docx,
            Some("xlsx") => return Xlsx,
            Some("pptx") => return Pptx,
            _ => {}
        }
    }
    Zip
}

/// Text formats have no magic: require text-looking content, then trust the extension.
fn text(h: &[u8], ext: Option<&str>) -> Option<Format> {
    // CSV/TXT/MD saved by Windows tools are often UTF-16 (BOM) or Windows-1252, not UTF-8:
    // the extension plus "no NUL bytes" (or a UTF-16 BOM) is enough for those three. The
    // engines decode them (`engines::text`).
    let plain = matches!(ext, Some("csv" | "txt" | "text" | "md" | "markdown"));
    if plain && (h.starts_with(b"\xFF\xFE") || h.starts_with(b"\xFE\xFF")) {
        return text_format(ext);
    }
    let body = h.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(h);
    if body.contains(&0) {
        return None;
    }
    // Valid UTF-8, allowing a code point cut off by the end of the buffer.
    match std::str::from_utf8(body) {
        Ok(_) => {}
        Err(e) if e.error_len().is_none() => {}
        Err(_) if plain => return text_format(ext),
        Err(_) => return None,
    }
    let start = body.trim_ascii_start();
    let lower: Vec<u8> = start.iter().take(512).map(u8::to_ascii_lowercase).collect();
    if (lower.starts_with(b"<?xml") || lower.starts_with(b"<svg") || lower.starts_with(b"<!doctype svg"))
        && lower.windows(4).any(|w| w == b"<svg")
    {
        return Some(Format::Svg);
    }
    match ext? {
        "svg" if lower.windows(4).any(|w| w == b"<svg") => Some(Format::Svg),
        "html" | "htm" => Some(Format::Html),
        _ => text_format(ext),
    }
}

fn text_format(ext: Option<&str>) -> Option<Format> {
    match ext? {
        "csv" => Some(Format::Csv),
        "md" | "markdown" => Some(Format::Md),
        "txt" | "text" => Some(Format::Txt),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Format::*;

    fn det(h: &[u8]) -> Option<Format> {
        detect(h, None).map(|d| d.format)
    }
    fn det_named(h: &[u8], name: &str) -> Option<Format> {
        detect(h, Some(OsStr::new(name))).map(|d| d.format)
    }
    fn ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let len = 16 + 4 * compat.len();
        let mut v = (len as u32).to_be_bytes().to_vec();
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(major);
        v.extend_from_slice(&[0, 0, 0, 0]);
        for c in compat {
            v.extend_from_slice(*c);
        }
        v
    }

    #[test]
    fn images() {
        assert_eq!(det(b"\x89PNG\r\n\x1a\n...."), Some(Png));
        assert_eq!(det(&[0xFF, 0xD8, 0xFF, 0xE1]), Some(Jpeg));
        assert_eq!(det(b"BM\0\0\0\0\0\0\0\0\0\0\0\0"), Some(Bmp));
        assert_eq!(det(b"II*\0abcd"), Some(Tiff));
        assert_eq!(det(b"MM\0*abcd"), Some(Tiff));
        assert_eq!(det(&[0, 0, 1, 0, 1, 0]), Some(Ico));
        assert_eq!(det(&[0, 0, 1, 0, 0, 0]), None);
        assert_eq!(det(&ftyp(b"heic", &[b"mif1", b"heic"])), Some(Heic));
        assert_eq!(det(&ftyp(b"avif", &[b"mif1"])), Some(Avif));
        assert_eq!(det(&ftyp(b"mif1", &[b"avif", b"miaf"])), Some(Avif));
        assert_eq!(det(&ftyp(b"mif1", &[b"heic"])), Some(Heic));
        assert_eq!(det(b"<?xml version=\"1.0\"?>\n<svg xmlns=..."), Some(Svg));
        assert_eq!(det(b"  <svg width=\"1\">"), Some(Svg));
    }

    #[test]
    fn content_beats_extension() {
        assert_eq!(det_named(b"\x89PNG\r\n\x1a\n", "holiday.jpg"), Some(Png));
        assert_eq!(det_named(b"hello", "x.mp4"), None);
    }

    #[test]
    fn gif_animation() {
        let mut g = b"GIF89a".to_vec();
        g.extend_from_slice(&[1, 0, 1, 0, 0x80, 0, 0]); // 1x1, 2-colour global table
        g.extend_from_slice(&[0; 6]);
        let frame = [0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x4C, 0x01, 0];
        g.extend_from_slice(&[0x21, 0xF9, 4, 0, 0, 0, 0, 0]); // graphic control ext
        g.extend_from_slice(&frame);
        let still = detect(&[&g[..], &[0x3B]].concat(), None).unwrap();
        assert_eq!((still.format, still.animated), (Gif, false));
        g.extend_from_slice(&frame);
        assert!(detect(&g, None).unwrap().animated);
    }

    #[test]
    fn webp_animation() {
        let mut w = b"RIFF\0\0\0\0WEBPVP8X\x0a\0\0\0".to_vec();
        w.push(0x02);
        assert!(detect(&w, None).unwrap().animated);
        let s = detect(b"RIFF\0\0\0\0WEBPVP8 \0\0\0\0", None).unwrap();
        assert_eq!((s.format, s.animated), (WebP, false));
    }

    #[test]
    fn audio() {
        assert_eq!(det(b"ID3\x04\0\0\0\0\0\0\xFF\xFB\x90\0"), Some(Mp3));
        assert_eq!(det(b"ID3\x04\0\0\0\0\0\0\xFF\xF1\x50\x80"), Some(Aac));
        assert_eq!(det(&[0xFF, 0xFB, 0x90, 0x00]), Some(Mp3));
        assert_eq!(det(&[0xFF, 0xF1, 0x50, 0x80]), Some(Aac));
        assert_eq!(det(b"RIFF\0\0\0\0WAVEfmt "), Some(Wav));
        assert_eq!(det(b"FORM\0\0\0\0AIFF"), Some(Aiff));
        assert_eq!(det(b"fLaC\0\0\0\x22"), Some(Flac));
        let ogg_page = |p: &[u8]| [&b"OggS"[..], &[0; 22], &[1, p.len() as u8], p].concat();
        assert_eq!(det(&ogg_page(b"\x01vorbis\0\0")), Some(Ogg));
        assert_eq!(det(&ogg_page(b"OpusHead\x01")), Some(Opus));
        assert_eq!(det(&ogg_page(b"\x80theora")), None);
        assert_eq!(det(&ftyp(b"M4A ", &[b"isom"])), Some(M4a));
        assert_eq!(det_named(&ftyp(b"isom", &[b"mp41"]), "song.M4A"), Some(M4a));
        assert_eq!(det_named(&ASF_GUID, "a.wma"), Some(Wma));
    }

    #[test]
    fn video() {
        assert_eq!(det(&ftyp(b"isom", &[b"iso2", b"avc1"])), Some(Mp4));
        assert_eq!(det(&ftyp(b"qt  ", &[])), Some(Mov));
        assert_eq!(det(&ftyp(b"3gp5", &[])), Some(ThreeGp));
        assert_eq!(det(&ftyp(b"M4V ", &[])), Some(M4v));
        assert_eq!(det(b"\0\0\0\x08wide\0\0\0\0mdat"), Some(Mov));
        assert_eq!(det(b"RIFF\0\0\0\0AVI LIST"), Some(Avi));
        assert_eq!(det(&ASF_GUID), Some(Wmv));
        assert_eq!(det(b"FLV\x01\x05"), Some(Flv));
        let ebml = |dt: &[u8]| {
            [
                &[0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x86, 0x81, 1, 0x42, 0x82][..],
                &[0x80 | dt.len() as u8],
                dt,
            ]
            .concat()
        };
        assert_eq!(det(&ebml(b"webm")), Some(WebM));
        assert_eq!(det(&ebml(b"matroska")), Some(Mkv));
        let mut ts = vec![0u8; 188 * 3];
        (0..3).for_each(|k| ts[k * 188] = 0x47);
        assert_eq!(det(&ts), Some(Ts));
    }

    #[test]
    fn archives_and_docs() {
        assert_eq!(det(b"PK\x03\x04\x14\0\0\0"), Some(Zip));
        assert_eq!(det(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0, 4]), Some(SevenZ));
        assert_eq!(det(b"Rar!\x1a\x07\x00"), Some(Rar));
        assert_eq!(det(b"Rar!\x1a\x07\x01\x00"), Some(Rar));
        assert_eq!(det(&[0x1F, 0x8B, 8, 0]), Some(Gzip));
        assert_eq!(det(b"BZh91AY"), Some(Bzip2));
        assert_eq!(det(&[0xFD, b'7', b'z', b'X', b'Z', 0]), Some(Xz));
        assert_eq!(det(&[0x28, 0xB5, 0x2F, 0xFD]), Some(Zstd));
        assert_eq!(det(b"MSCF\0\0\0\0"), Some(Cab));
        let mut tar = vec![0u8; 512];
        tar[257..263].copy_from_slice(b"ustar\0");
        assert_eq!(det(&tar), Some(Tar));
        let mut iso = vec![0u8; 32774];
        iso[32769..32774].copy_from_slice(b"CD001");
        assert_eq!(det(&iso), Some(Iso));
        assert_eq!(det(b"%PDF-1.7\n"), Some(Pdf));
        assert_eq!(det(b"{\\rtf1\\ansi"), Some(Rtf));
        let mut local = b"PK\x03\x04".to_vec();
        local.extend_from_slice(&[0; 26]);
        let odt = [&local[..], b"mimetypeapplication/vnd.oasis.opendocument.text"].concat();
        assert_eq!(det(&odt), Some(Odt));
        let ods = [&local[..], b"mimetypeapplication/vnd.oasis.opendocument.spreadsheet"].concat();
        assert_eq!(det(&ods), Some(Ods));
        let xlsx = [&local[..], b"[Content_Types].xml....PK\x03\x04....xl/workbook.xml"].concat();
        assert_eq!(det(&xlsx), Some(Xlsx));
        assert_eq!(det_named(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1], "a.xls"), Some(Xls));
        assert_eq!(det(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]), None);
        // Password-protected OOXML is OLE2: keep the format (engine says password_required).
        assert_eq!(det_named(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1], "Budget.XLSX"), Some(Xlsx));
        assert_eq!(det_named(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1], "a.docx"), Some(Docx));
        assert_eq!(det_named(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1], "a.doc"), None);
    }

    #[test]
    fn text_formats() {
        assert_eq!(det_named(b"a,b\n1,2\n", "data.csv"), Some(Csv));
        assert_eq!(det_named("# Héllo\n".as_bytes(), "README.MD"), Some(Md));
        assert_eq!(det_named(b"\xEF\xBB\xBFplain", "notes.txt"), Some(Txt));
        assert_eq!(det_named(b"bin\0ary", "notes.txt"), None);
        // Windows tools: Windows-1252 and UTF-16 (BOM) text, by extension (engines decode).
        assert_eq!(det_named(b"Caf\xE9;Stra\xDFe\r\n", "excel.csv"), Some(Csv));
        assert_eq!(det_named(b"\xFF\xFEa\0,\0b\0", "unicode.csv"), Some(Csv));
        assert_eq!(det_named(b"\xFE\xFF\0#\0 \0H", "notes.md"), Some(Md));
        // ...but not for other extensions, and never with NULs and no BOM.
        assert_eq!(det_named(b"Caf\xE9 au lait", "page.html"), None);
        assert_eq!(det_named(b"\xE9t\xE9\0", "notes.txt"), None);
        assert_eq!(det(b"\xFF\xFEa\0b\0"), None, "UTF-16 BOM is not MPEG audio");
        assert_eq!(det(b"a,b\n1,2\n"), None);
        // Multi-byte char cut off at the end of the buffer is still text.
        assert_eq!(det_named(&"é".as_bytes()[..1], "x.txt"), Some(Txt));
    }

    #[test]
    fn names_and_mimes() {
        assert_eq!(Format::from_name("JPEG"), Some(Jpeg));
        assert_eq!(Format::from_name(".tif"), Some(Tiff));
        assert_eq!(Format::from_name("tar.zst"), Some(Zstd));
        assert_eq!(Format::from_name("exe"), None);
        assert_eq!(Format::from_mime("image/jpeg"), Some(Jpeg));
        assert_eq!(Format::from_mime("audio/x-vorbis+ogg"), Some(Ogg));
        assert_eq!(Format::from_mime("application/x-compressed-tar"), Some(Gzip));
        for f in Format::ALL {
            assert_eq!(Format::from_name(f.ext()), Some(*f), "{f:?}");
        }
    }

    #[test]
    fn serde_uses_extensions() {
        assert_eq!(
            serde_json::to_string(&[WebP, Jpeg, SevenZ, ThreeGp]).unwrap(),
            r#"["webp","jpg","7z","3gp"]"#
        );
        assert_eq!(serde_json::from_str::<Format>(r#""jpeg""#).unwrap(), Jpeg);
        assert!(serde_json::from_str::<Format>(r#""exe""#).is_err());
        for f in Format::ALL {
            let json = serde_json::to_string(f).unwrap();
            assert_eq!(serde_json::from_str::<Format>(&json).unwrap(), *f);
        }
    }

    #[test]
    fn never_panics_on_short_or_garbage_input() {
        for len in 0..64 {
            for fill in [0u8, 0xFF, 0x47, b'P'] {
                let _ = detect(&vec![fill; len], Some(OsStr::new("x.txt")));
            }
        }
        let _ = detect(b"GIF89a\x01\x00\x01\x00\x87", None);
        let _ = detect(b"ID3\x04\0\0\x7f\x7f\x7f\x7f", None);
        let _ = detect(b"\xff\xff\xff\xffftypmif1", None);
    }
}
