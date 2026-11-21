//! User settings (`settings.json` in the config folder, `CLAUDE.md` Output + files). Every
//! field has a default, unknown fields are ignored (an older Khepri reads a newer file), and
//! a missing file means all defaults. The helper reads it when it starts.

use crate::safety::Caps;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// The helper exits after this many seconds with no jobs and no open app.
    pub idle_timeout_s: u64,
    /// Jobs running at once across all pools; 0 = automatic (cores, limited by memory).
    pub max_parallel_jobs: usize,
    /// "Convert contents" includes subfolders.
    pub recursive_folders: bool,
    /// Archive extraction limits.
    pub extraction: Caps,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            idle_timeout_s: 300,
            max_parallel_jobs: 0,
            recursive_folders: false,
            extraction: Caps::default(),
        }
    }
}

impl Settings {
    /// Parse a settings file. Values out of range are clamped (an idle timeout of 0 would
    /// make every client start a fresh helper).
    pub fn parse(text: &str) -> Result<Settings, String> {
        let mut s: Settings = serde_json::from_str(text).map_err(|e| e.to_string())?;
        s.idle_timeout_s = s.idle_timeout_s.clamp(5, 7 * 24 * 3600);
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_partial_files_and_unknown_fields() {
        assert_eq!(Settings::parse("{}").unwrap(), Settings::default());
        let s = Settings::parse(
            r#"{"recursive_folders": true, "extraction": {"max_entries": 10}, "from_the_future": 1}"#,
        )
        .unwrap();
        assert!(s.recursive_folders);
        assert_eq!(s.extraction.max_entries, 10);
        assert_eq!(s.extraction.max_ratio, Caps::default().max_ratio, "other caps keep defaults");
        assert_eq!(s.idle_timeout_s, 300);
        assert_eq!(Settings::parse(r#"{"idle_timeout_s": 0}"#).unwrap().idle_timeout_s, 5);
        assert!(Settings::parse(r#"{"idle_timeout_s": "soon"}"#).is_err());
        assert!(Settings::parse("not json").is_err());
    }

    #[test]
    fn round_trip() {
        let s = Settings { max_parallel_jobs: 3, ..Settings::default() };
        assert_eq!(Settings::parse(&serde_json::to_string(&s).unwrap()).unwrap(), s);
    }
}
