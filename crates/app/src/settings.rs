//! The Settings screen's values <-> `core::settings::Settings` (no Slint: unit-tested). The
//! app keeps the loaded `Settings` and only changes what the screen shows, so fields it
//! doesn't show survive; `platform::save_settings` keeps keys this version doesn't know.

use spindle_core::settings::{OutputRule, Quality, Settings};

/// Same (decimal) GB as `core::safety`'s caps.
const GB: u64 = 1_000_000_000;
use std::path::PathBuf;

/// What the screen edits, in the units it shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Form {
    /// Index into `Quality::ALL`.
    pub quality: usize,
    /// Index into `OUTPUT_RULES`.
    pub output: usize,
    pub output_folder: Option<PathBuf>,
    pub recursive: bool,
    /// 0 = automatic.
    pub parallel: u32,
    pub idle_minutes: u32,
    pub max_total_gb: u32,
    pub max_entries: u32,
    pub max_ratio: u32,
    pub worker_mb: u32,
    pub video_worker_mb: u32,
}

pub const OUTPUT_RULES: [(OutputRule, &str); 3] = [
    (OutputRule::NextToSource, "Next to the original"),
    (OutputRule::Downloads, "Downloads/Spindle"),
    (OutputRule::Folder, "A folder I choose"),
];

pub const QUALITY_LABELS: [&str; 3] = ["Fast", "Balanced", "Smallest"];

/// Bounds the screen enforces (the helper clamps too).
pub const MIN_MEMORY_MB: u32 = 512;
pub const MAX_PARALLEL: u32 = 64;
pub const MAX_IDLE_MINUTES: u32 = 24 * 60;

/// Worker memory can't go past half the RAM (`core::sandbox::memory_cap`); unknown RAM: 64 GB.
pub fn max_memory_mb(total_ram: Option<u64>) -> u32 {
    let half = total_ram.map_or(64 * 1024, |r| r / 2 / (1024 * 1024));
    u32::try_from(half).unwrap_or(u32::MAX).max(MIN_MEMORY_MB)
}

pub fn form(s: &Settings, total_ram: Option<u64>) -> Form {
    let max_mem = max_memory_mb(total_ram);
    let mb = |v: u64| u32::try_from(v).unwrap_or(u32::MAX).clamp(MIN_MEMORY_MB, max_mem);
    Form {
        quality: Quality::ALL.iter().position(|q| *q == s.quality).unwrap_or(0),
        output: OUTPUT_RULES.iter().position(|(r, _)| *r == s.output).unwrap_or(0),
        output_folder: s.output_folder.clone(),
        recursive: s.recursive_folders,
        parallel: u32::try_from(s.max_parallel_jobs).unwrap_or(MAX_PARALLEL).min(MAX_PARALLEL),
        idle_minutes: u32::try_from(s.idle_timeout_s.div_ceil(60))
            .unwrap_or(MAX_IDLE_MINUTES)
            .clamp(1, MAX_IDLE_MINUTES),
        max_total_gb: u32::try_from(s.extraction.max_total_bytes / GB).unwrap_or(u32::MAX).max(1),
        max_entries: u32::try_from(s.extraction.max_entries).unwrap_or(u32::MAX).max(1),
        max_ratio: (s.extraction.max_ratio.round() as u32).max(1),
        worker_mb: mb(s.worker_memory_mb),
        video_worker_mb: mb(s.video_worker_memory_mb),
    }
}

/// `base` (the loaded settings) with the screen's values: everything the screen doesn't show
/// is kept. A "folder" rule without a folder falls back to next to the source.
pub fn apply(base: &Settings, f: &Form) -> Settings {
    let mut s = base.clone();
    s.quality = Quality::ALL.get(f.quality).copied().unwrap_or_default();
    s.output = OUTPUT_RULES.get(f.output).map(|(r, _)| *r).unwrap_or_default();
    s.output_folder = f.output_folder.clone();
    if s.output == OutputRule::Folder && s.output_folder.is_none() {
        s.output = OutputRule::NextToSource;
    }
    s.recursive_folders = f.recursive;
    s.max_parallel_jobs = f.parallel.min(MAX_PARALLEL) as usize;
    s.idle_timeout_s = u64::from(f.idle_minutes.clamp(1, MAX_IDLE_MINUTES)) * 60;
    s.extraction.max_total_bytes = u64::from(f.max_total_gb.max(1)) * GB;
    s.extraction.max_entries = u64::from(f.max_entries.max(1));
    s.extraction.max_ratio = f64::from(f.max_ratio.max(1));
    s.worker_memory_mb = u64::from(f.worker_mb.max(MIN_MEMORY_MB));
    s.video_worker_memory_mb = u64::from(f.video_worker_mb.max(MIN_MEMORY_MB));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAM_16G: Option<u64> = Some(16 * 1024 * 1024 * 1024);

    #[test]
    fn defaults_round_trip() {
        let d = Settings::default();
        let f = form(&d, RAM_16G);
        assert_eq!((f.quality, f.output, f.parallel, f.idle_minutes), (0, 0, 0, 5));
        assert_eq!((f.max_total_gb, f.max_entries, f.max_ratio), (20, 100_000, 200));
        assert_eq!((f.worker_mb, f.video_worker_mb), (2048, 4096));
        assert_eq!(apply(&d, &f), d, "showing and saving the defaults changes nothing");
    }

    #[test]
    fn edits_apply_and_hidden_fields_stay() {
        let base = Settings {
            extraction: spindle_core::safety::Caps { ratio_floor_bytes: 7, ..Default::default() },
            ..Settings::default()
        };
        let mut f = form(&base, RAM_16G);
        f.quality = 2;
        f.output = 2;
        f.output_folder = Some(PathBuf::from("/out"));
        f.recursive = true;
        f.parallel = 3;
        f.idle_minutes = 30;
        f.worker_mb = 1024;
        let s = apply(&base, &f);
        assert_eq!(s.quality, Quality::Smallest);
        assert_eq!(
            (s.output, s.output_folder.as_deref()),
            (OutputRule::Folder, Some(std::path::Path::new("/out")))
        );
        assert!(s.recursive_folders);
        assert_eq!((s.max_parallel_jobs, s.idle_timeout_s, s.worker_memory_mb), (3, 1800, 1024));
        assert_eq!(s.extraction.ratio_floor_bytes, 7, "not on the screen: kept");
    }

    #[test]
    fn bounds() {
        assert_eq!(max_memory_mb(RAM_16G), 8192);
        assert_eq!(max_memory_mb(Some(512 * 1024 * 1024)), MIN_MEMORY_MB, "never below the minimum");
        let big = Settings { worker_memory_mb: 1 << 20, idle_timeout_s: 30, ..Settings::default() };
        let f = form(&big, RAM_16G);
        assert_eq!((f.worker_mb, f.idle_minutes), (8192, 1), "capped at RAM/2; at least a minute");
        // A folder rule with no folder isn't saved as such.
        let mut f = form(&Settings::default(), RAM_16G);
        f.output = 2;
        assert_eq!(apply(&Settings::default(), &f).output, OutputRule::NextToSource);
    }
}
