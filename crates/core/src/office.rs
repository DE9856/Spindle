//! Office engines (phase 6): which installed program converts each group of documents.
//! Detection itself is OS code (`platform::detect_office`); this is the pure part: what a
//! set of installed programs can do, and which one handles a job.

use crate::format::Format;
use crate::matrix::Capabilities;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// A program that converts documents. MS Office apps are driven over COM (Windows only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfficeApp {
    Word,
    Excel,
    PowerPoint,
    LibreOffice,
}

impl OfficeApp {
    /// The Microsoft apps the Office host drives (`spindle --worker --office <arg>`).
    pub const MS: [OfficeApp; 3] = [Self::Word, Self::Excel, Self::PowerPoint];

    /// The host's command-line name: `word`, `excel`, `powerpoint`, `libreoffice`.
    pub fn arg(self) -> &'static str {
        match self {
            Self::Word => "word",
            Self::Excel => "excel",
            Self::PowerPoint => "powerpoint",
            Self::LibreOffice => "libreoffice",
        }
    }

    pub fn from_arg(s: &str) -> Option<OfficeApp> {
        [Self::Word, Self::Excel, Self::PowerPoint, Self::LibreOffice].into_iter().find(|a| a.arg() == s)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Word => "Word",
            Self::Excel => "Excel",
            Self::PowerPoint => "PowerPoint",
            Self::LibreOffice => "LibreOffice",
        }
    }
}

/// Documents an Office program handles together (inputs and outputs of one app).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocGroup {
    /// DOCX ODT RTF (Word / Writer).
    Text,
    /// XLSX XLS ODS (Excel / Calc). XLS is input-only.
    Sheet,
    /// PPTX ODP (PowerPoint / Impress).
    Slides,
}

impl DocGroup {
    pub const ALL: [DocGroup; 3] = [Self::Text, Self::Sheet, Self::Slides];

    /// The group an Office input belongs to.
    pub fn of(f: Format) -> Option<DocGroup> {
        match f {
            Format::Docx | Format::Odt | Format::Rtf => Some(Self::Text),
            Format::Xlsx | Format::Xls | Format::Ods => Some(Self::Sheet),
            Format::Pptx | Format::Odp => Some(Self::Slides),
            _ => None,
        }
    }

    /// The Microsoft app for this group.
    pub fn ms_app(self) -> OfficeApp {
        match self {
            Self::Text => OfficeApp::Word,
            Self::Sheet => OfficeApp::Excel,
            Self::Slides => OfficeApp::PowerPoint,
        }
    }
}

/// Which installed programs Spindle may use (`SPINDLE_OFFICE`, for tests and comparisons).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OfficeChoice {
    /// Microsoft's app for a group when installed, else LibreOffice.
    #[default]
    Auto,
    MsOffice,
    LibreOffice,
    /// As if nothing were installed.
    None,
}

impl OfficeChoice {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "msoffice" | "ms" | "office" => Some(Self::MsOffice),
            "libreoffice" | "lo" => Some(Self::LibreOffice),
            "none" | "off" => Some(Self::None),
            _ => None,
        }
    }
}

/// Office programs found on this machine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficeInstall {
    /// MS Office apps with a working COM registration (Windows).
    #[serde(default)]
    pub word: bool,
    #[serde(default)]
    pub excel: bool,
    #[serde(default)]
    pub powerpoint: bool,
    /// LibreOffice's `program` folder (holds `soffice`).
    #[serde(default)]
    pub libreoffice: Option<PathBuf>,
    /// Installs found but not usable, one sentence each ("LibreOffice from Flatpak isn't
    /// supported"). Shown by `spindle info` and About.
    #[serde(default)]
    pub notes: Vec<String>,
}

impl OfficeInstall {
    /// Keep only what `choice` allows.
    pub fn restricted(mut self, choice: OfficeChoice) -> Self {
        match choice {
            OfficeChoice::Auto => {}
            OfficeChoice::MsOffice => self.libreoffice = None,
            OfficeChoice::LibreOffice => (self.word, self.excel, self.powerpoint) = (false, false, false),
            OfficeChoice::None => self = OfficeInstall { notes: self.notes, ..Default::default() },
        }
        self
    }

    fn has(&self, app: OfficeApp) -> bool {
        match app {
            OfficeApp::Word => self.word,
            OfficeApp::Excel => self.excel,
            OfficeApp::PowerPoint => self.powerpoint,
            OfficeApp::LibreOffice => self.libreoffice.is_some(),
        }
    }

    /// The program that converts `group`: Microsoft's app if installed, else LibreOffice.
    pub fn engine(&self, group: DocGroup) -> Option<OfficeApp> {
        [group.ms_app(), OfficeApp::LibreOffice].into_iter().find(|a| self.has(*a))
    }

    /// The program for converting `input` (None: not an Office document, or nothing installed).
    pub fn engine_for(&self, input: Format) -> Option<OfficeApp> {
        self.engine(DocGroup::of(input)?)
    }

    /// What the target matrix may offer.
    pub fn capabilities(&self) -> Capabilities {
        Capabilities {
            text: self.engine(DocGroup::Text).is_some(),
            sheet: self.engine(DocGroup::Sheet).is_some(),
            slides: self.engine(DocGroup::Slides).is_some(),
        }
    }

    /// The programs in use, for `spindle info` and About: `Word, Excel, PowerPoint`,
    /// `Word, LibreOffice (sheets, slides)`, `LibreOffice`, or `not detected`.
    pub fn summary(&self) -> String {
        let mut ms: Vec<&str> = Vec::new();
        let mut lo: Vec<&str> = Vec::new();
        for (g, name) in DocGroup::ALL.into_iter().zip(["documents", "sheets", "slides"]) {
            match self.engine(g) {
                Some(OfficeApp::LibreOffice) => lo.push(name),
                Some(app) => ms.push(app.label()),
                None => {}
            }
        }
        let lo_part = match lo.len() {
            0 => None,
            3 => Some("LibreOffice".to_owned()),
            _ => Some(format!("LibreOffice ({})", lo.join(", "))),
        };
        let parts: Vec<String> = ms.into_iter().map(str::to_owned).chain(lo_part).collect();
        if parts.is_empty() { "not detected".to_owned() } else { parts.join(", ") }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms_all() -> OfficeInstall {
        OfficeInstall { word: true, excel: true, powerpoint: true, ..Default::default() }
    }
    fn lo() -> OfficeInstall {
        OfficeInstall {
            libreoffice: Some(PathBuf::from("/usr/lib64/libreoffice/program")),
            ..Default::default()
        }
    }

    #[test]
    fn engines_prefer_microsoft_then_libreoffice() {
        let both = OfficeInstall { word: true, ..lo() };
        assert_eq!(both.engine(DocGroup::Text), Some(OfficeApp::Word));
        assert_eq!(both.engine(DocGroup::Sheet), Some(OfficeApp::LibreOffice));
        assert_eq!(both.engine_for(Format::Xls), Some(OfficeApp::LibreOffice));
        assert_eq!(both.engine_for(Format::Csv), None);
        assert_eq!(OfficeInstall::default().engine(DocGroup::Slides), None);
        assert_eq!(ms_all().engine_for(Format::Odp), Some(OfficeApp::PowerPoint));
    }

    #[test]
    fn capabilities_per_group() {
        assert_eq!(OfficeInstall::default().capabilities(), Capabilities::NONE);
        assert_eq!(ms_all().capabilities(), Capabilities::ALL);
        assert_eq!(lo().capabilities(), Capabilities::ALL);
        let excel = OfficeInstall { excel: true, ..Default::default() };
        assert_eq!(excel.capabilities(), Capabilities { text: false, sheet: true, slides: false });
    }

    #[test]
    fn choice_restricts() {
        let both = OfficeInstall { notes: vec!["n".into()], ..OfficeInstall { word: true, ..lo() } };
        assert_eq!(
            both.clone().restricted(OfficeChoice::LibreOffice).engine(DocGroup::Text),
            Some(OfficeApp::LibreOffice)
        );
        assert_eq!(both.clone().restricted(OfficeChoice::MsOffice).engine(DocGroup::Sheet), None);
        let none = both.clone().restricted(OfficeChoice::None);
        assert_eq!(none.capabilities(), Capabilities::NONE);
        assert_eq!(none.notes, ["n"], "notes survive");
        assert_eq!(both.restricted(OfficeChoice::Auto).engine(DocGroup::Text), Some(OfficeApp::Word));
        assert_eq!(OfficeChoice::parse("LibreOffice"), Some(OfficeChoice::LibreOffice));
        assert_eq!(OfficeChoice::parse(""), Some(OfficeChoice::Auto));
        assert_eq!(OfficeChoice::parse("x"), None);
    }

    #[test]
    fn app_args_round_trip() {
        for a in [OfficeApp::Word, OfficeApp::Excel, OfficeApp::PowerPoint, OfficeApp::LibreOffice] {
            assert_eq!(OfficeApp::from_arg(a.arg()), Some(a));
        }
        assert_eq!(OfficeApp::from_arg("Word"), None);
    }

    #[test]
    fn summaries() {
        assert_eq!(OfficeInstall::default().summary(), "not detected");
        assert_eq!(ms_all().summary(), "Word, Excel, PowerPoint");
        assert_eq!(lo().summary(), "LibreOffice");
        assert_eq!(OfficeInstall { word: true, ..lo() }.summary(), "Word, LibreOffice (sheets, slides)");
        assert_eq!(OfficeInstall { excel: true, ..Default::default() }.summary(), "Excel");
    }

    #[test]
    fn serde_round_trip() {
        let i = OfficeInstall { word: true, notes: vec!["x".into()], ..lo() };
        let back: OfficeInstall = serde_json::from_str(&serde_json::to_string(&i).unwrap()).unwrap();
        assert_eq!(back, i);
        assert_eq!(serde_json::from_str::<OfficeInstall>("{}").unwrap(), OfficeInstall::default());
    }
}
