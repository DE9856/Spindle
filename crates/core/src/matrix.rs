//! Conversion target matrix: which outputs each input can be converted to.
//! Mirrors the "Conversion matrix" section of `CLAUDE.md`.

use crate::format::{Category, Detected, Format};
use serde::{Deserialize, Serialize};

/// What the machine has, for targets that depend on optional engines: an Office program
/// per document group (`office::OfficeInstall::capabilities`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    /// DOCX/ODT/RTF: Word or LibreOffice.
    pub text: bool,
    /// XLSX/XLS/ODS beyond CSV: Excel or LibreOffice.
    pub sheet: bool,
    /// PPTX/ODP: PowerPoint or LibreOffice.
    pub slides: bool,
}

impl Capabilities {
    pub const NONE: Capabilities = Capabilities { text: false, sheet: false, slides: false };
    pub const ALL: Capabilities = Capabilities { text: true, sheet: true, slides: true };
}

/// Archive formats Spindle can create. RAR creation is never offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveKind {
    Zip,
    #[serde(rename = "7z")]
    SevenZ,
    #[serde(rename = "tar.gz")]
    TarGz,
    #[serde(rename = "tar.zst")]
    TarZst,
}

impl ArchiveKind {
    pub const ALL: &'static [ArchiveKind] = &[Self::Zip, Self::SevenZ, Self::TarGz, Self::TarZst];

    pub fn ext(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::SevenZ => "7z",
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
            "zip" => Some(Self::Zip),
            "7z" => Some(Self::SevenZ),
            "tar.gz" | "tgz" => Some(Self::TarGz),
            "tar.zst" | "tzst" => Some(Self::TarZst),
            _ => None,
        }
    }
}

use Format::*;

const IMAGE_IN: &[Format] = &[Png, Jpeg, WebP, Bmp, Gif, Tiff, Ico, Heic, Avif, Svg];
const IMAGE_OUT: &[Format] = &[Png, Jpeg, WebP, Avif, Tiff, Gif, Bmp, Ico, Pdf];
const AUDIO_IN: &[Format] = &[Mp3, Wav, Flac, Ogg, M4a, Aac, Opus, Wma, Aiff];
const AUDIO_OUT: &[Format] = &[Mp3, M4a, Opus, Ogg, Flac, Wav];
const VIDEO_IN: &[Format] = &[Mp4, Mkv, Mov, Avi, WebM, Wmv, Flv, M4v, Ts, ThreeGp];
const VIDEO_OUT: &[Format] = &[Mp4, Mkv, Mov, WebM, Avi, Gif];
/// Animated GIF/WebP can become video (GIF -> MP4 etc.).
const ANIMATED_OUT: &[Format] = &[Mp4, WebM, Mkv, Mov];
const OFFICE_TEXT: &[Format] = &[Docx, Odt, Rtf];
const OFFICE_SHEET: &[Format] = &[Xlsx, Ods];
const OFFICE_SLIDES: &[Format] = &[Pptx, Odp];

/// Every target `input` can be converted to, in menu order. Never includes the input's own format.
pub fn convert_targets(input: Detected, caps: Capabilities) -> Vec<Format> {
    let f = input.format;
    let mut out: Vec<Format> = Vec::new();
    let mut add = |list: &[Format]| {
        for t in list {
            if *t != f && !out.contains(t) {
                out.push(*t);
            }
        }
    };

    if IMAGE_IN.contains(&f) {
        add(IMAGE_OUT);
        if input.animated {
            add(ANIMATED_OUT);
        }
    } else if AUDIO_IN.contains(&f) {
        add(AUDIO_OUT);
    } else if VIDEO_IN.contains(&f) {
        add(VIDEO_OUT);
        add(AUDIO_OUT);
    } else {
        // Documents: built-in tier first, then Office tier.
        match f {
            Csv => add(&[Xlsx]),
            Md => add(&[Html, Pdf]),
            Txt => add(&[Pdf]),
            _ => {}
        }
        if matches!(f, Xlsx | Xls | Ods) {
            add(&[Csv]);
        }
        for (group, present) in
            [(OFFICE_TEXT, caps.text), (OFFICE_SHEET, caps.sheet), (OFFICE_SLIDES, caps.slides)]
        {
            if present && (group.contains(&f) || (f == Xls && group == OFFICE_SHEET)) {
                add(&[Pdf]);
                add(group);
            }
        }
    }
    out
}

/// True if `input` can be converted to `target`.
pub fn can_convert(input: Detected, target: Format, caps: Capabilities) -> bool {
    convert_targets(input, caps).contains(&target)
}

/// Archives Spindle can extract (libarchive).
pub fn can_extract(f: Format) -> bool {
    f.category() == Category::Archive
}

/// A document pair Spindle converts itself (no Office engine): spreadsheets <-> CSV,
/// Markdown -> HTML/PDF, TXT -> PDF. These run in the per-core pool; Office pairs in `Docs`.
pub fn builtin_document(from: Format, to: Format) -> bool {
    matches!((from, to), (Csv, Xlsx) | (Xlsx | Xls | Ods, Csv) | (Md, Html | Pdf) | (Txt, Pdf))
}

/// A conversion that may write several files: a workbook -> one CSV per sheet. The helper
/// reserves a staging folder; one sheet comes out as a single file, several as a folder.
pub fn writes_folder(from: Format, to: Format) -> bool {
    matches!((from, to), (Xlsx | Xls | Ods, Csv))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(format: Format) -> Detected {
        Detected { format, animated: false }
    }
    const NO_OFFICE: Capabilities = Capabilities::NONE;
    const OFFICE: Capabilities = Capabilities::ALL;

    #[test]
    fn images() {
        let t = convert_targets(d(Png), NO_OFFICE);
        assert!(!t.contains(&Png));
        assert!(t.contains(&Jpeg) && t.contains(&Pdf) && t.contains(&Ico));
        assert!(!t.contains(&Mp4), "still image must not offer video");
        // HEIC and SVG are input-only.
        assert!(!convert_targets(d(Jpeg), NO_OFFICE).contains(&Heic));
        assert!(!convert_targets(d(Jpeg), NO_OFFICE).contains(&Svg));
        assert_eq!(convert_targets(d(Heic), NO_OFFICE), IMAGE_OUT);
    }

    #[test]
    fn animated_images_offer_video() {
        let gif = Detected { format: Gif, animated: true };
        let t = convert_targets(gif, NO_OFFICE);
        assert!(t.contains(&Mp4) && t.contains(&WebM) && !t.contains(&Gif));
    }

    #[test]
    fn audio_and_video() {
        let a = convert_targets(d(Wma), NO_OFFICE);
        assert_eq!(a, AUDIO_OUT);
        assert!(!a.contains(&Mp4));
        let v = convert_targets(d(Mkv), NO_OFFICE);
        assert!(v.contains(&Mp4) && v.contains(&Gif) && v.contains(&Mp3) && !v.contains(&Mkv));
        assert!(!convert_targets(d(Flac), NO_OFFICE).contains(&Flac));
    }

    #[test]
    fn documents_depend_on_office() {
        assert_eq!(convert_targets(d(Csv), NO_OFFICE), [Xlsx]);
        assert_eq!(convert_targets(d(Md), NO_OFFICE), [Html, Pdf]);
        assert_eq!(convert_targets(d(Xlsx), NO_OFFICE), [Csv]);
        assert!(convert_targets(d(Docx), NO_OFFICE).is_empty());
        assert_eq!(convert_targets(d(Docx), OFFICE), [Pdf, Odt, Rtf]);
        assert_eq!(convert_targets(d(Xls), OFFICE), [Csv, Pdf, Xlsx, Ods]);
        assert_eq!(convert_targets(d(Pptx), OFFICE), [Pdf, Odp]);
        assert!(convert_targets(d(Pdf), OFFICE).is_empty());
    }

    #[test]
    fn office_groups_are_independent() {
        // Excel only: sheets gain PDF/ODS/XLSX, Word and PowerPoint files stay without targets.
        let excel = Capabilities { sheet: true, ..Capabilities::NONE };
        assert_eq!(convert_targets(d(Xlsx), excel), [Csv, Pdf, Ods]);
        assert_eq!(convert_targets(d(Xls), excel), [Csv, Pdf, Xlsx, Ods]);
        assert!(convert_targets(d(Docx), excel).is_empty());
        assert!(convert_targets(d(Pptx), excel).is_empty());
        let word = Capabilities { text: true, ..Capabilities::NONE };
        assert_eq!(convert_targets(d(Rtf), word), [Pdf, Docx, Odt]);
        assert_eq!(convert_targets(d(Ods), word), [Csv], "built-in CSV only");
        let slides = Capabilities { slides: true, ..Capabilities::NONE };
        assert_eq!(convert_targets(d(Odp), slides), [Pdf, Pptx]);
        // Built-in pairs never depend on Office.
        for caps in [Capabilities::NONE, excel, word, slides, Capabilities::ALL] {
            assert!(can_convert(d(Csv), Xlsx, caps) && can_convert(d(Md), Pdf, caps));
        }
    }

    #[test]
    fn builtin_documents_and_folder_outputs() {
        assert!(builtin_document(Csv, Xlsx) && builtin_document(Ods, Csv) && builtin_document(Txt, Pdf));
        assert!(!builtin_document(Docx, Pdf) && !builtin_document(Xlsx, Pdf) && !builtin_document(Csv, Pdf));
        assert!(writes_folder(Xlsx, Csv) && writes_folder(Xls, Csv) && writes_folder(Ods, Csv));
        assert!(!writes_folder(Csv, Xlsx) && !writes_folder(Xlsx, Ods));
        // Every built-in pair is in the matrix without Office.
        for (f, t) in [(Csv, Xlsx), (Xlsx, Csv), (Xls, Csv), (Ods, Csv), (Md, Html), (Md, Pdf), (Txt, Pdf)] {
            assert!(builtin_document(f, t) && can_convert(d(f), t, NO_OFFICE), "{f:?} -> {t:?}");
        }
    }

    #[test]
    fn archives() {
        assert!(convert_targets(d(Zip), OFFICE).is_empty());
        assert!(can_extract(Rar) && can_extract(Zstd) && !can_extract(Pdf));
        assert_eq!(ArchiveKind::from_name("TGZ"), Some(ArchiveKind::TarGz));
        assert_eq!(ArchiveKind::from_name("rar"), None);
        for k in ArchiveKind::ALL {
            assert_eq!(ArchiveKind::from_name(k.ext()), Some(*k));
        }
    }

    #[test]
    fn every_format_has_a_role() {
        for f in Format::ALL {
            let d = d(*f);
            let usable = !convert_targets(d, OFFICE).is_empty() || can_extract(*f);
            // Outputs-only formats: PDF and HTML are produced, not converted from (PDF tools are separate).
            assert!(usable || matches!(f, Pdf | Html), "{f:?} has no targets");
        }
    }
}
