//! Archive safety: header pre-check and streaming write budget (rules 1-2 in `CLAUDE.md`).
//! Path rules (3) and link rules (4) are in [`crate::paths`].

use serde::{Deserialize, Serialize};
use thiserror::Error;

const GB: u64 = 1_000_000_000;

/// Extraction limits. Defaults from `CLAUDE.md`; all configurable in settings.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Caps {
    /// Max total uncompressed bytes (declared, and actually written).
    pub max_total_bytes: u64,
    /// Max number of entries.
    pub max_entries: u64,
    /// Max uncompressed / compressed ratio.
    pub max_ratio: f64,
    /// The ratio rule only applies once the declared total passes this size. Without a floor,
    /// harmless small archives (a 2 KB zip of a 1 MB log of zeros) would be refused.
    pub ratio_floor_bytes: u64,
}

impl Default for Caps {
    fn default() -> Self {
        Caps { max_total_bytes: 20 * GB, max_entries: 100_000, max_ratio: 200.0, ratio_floor_bytes: GB }
    }
}

/// Why an extraction was refused (maps to error code `safety_refused`).
#[derive(Debug, Error, PartialEq, Clone)]
pub enum SafetyError {
    #[error("archive would expand to {declared} bytes (limit {cap})")]
    TooLarge { declared: u64, cap: u64 },
    #[error("archive has {entries} entries (limit {cap})")]
    TooManyEntries { entries: u64, cap: u64 },
    #[error("compression ratio {ratio:.0}x (limit {cap:.0}x)")]
    RatioTooHigh { ratio: f64, cap: f64 },
    /// Not a safety problem: the output volume would drop below the free-space margin.
    #[error("would write {need} bytes; only {limit} may be written on this disk")]
    OutOfSpace { need: u64, limit: u64 },
}

impl SafetyError {
    /// `out_of_space` for [`SafetyError::OutOfSpace`], `safety_refused` for the rest.
    pub fn code(&self) -> crate::ErrorCode {
        match self {
            SafetyError::OutOfSpace { .. } => crate::ErrorCode::OutOfSpace,
            _ => crate::ErrorCode::SafetyRefused,
        }
    }
}

/// What the archive headers claim, collected before writing anything.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Declared {
    pub entries: u64,
    pub total_uncompressed: u64,
    /// Size of the archive file itself.
    pub archive_bytes: u64,
}

/// Rule 1: refuse from headers alone.
pub fn precheck(d: &Declared, caps: &Caps) -> Result<(), SafetyError> {
    if d.entries > caps.max_entries {
        return Err(SafetyError::TooManyEntries { entries: d.entries, cap: caps.max_entries });
    }
    if d.total_uncompressed > caps.max_total_bytes {
        return Err(SafetyError::TooLarge { declared: d.total_uncompressed, cap: caps.max_total_bytes });
    }
    if d.total_uncompressed > caps.ratio_floor_bytes {
        let ratio = d.total_uncompressed as f64 / d.archive_bytes.max(1) as f64;
        if ratio > caps.max_ratio {
            return Err(SafetyError::RatioTooHigh { ratio, cap: caps.max_ratio });
        }
    }
    Ok(())
}

/// Rule 2: counts bytes and entries as they are actually written; headers can lie
/// (7Z/RAR bombs, understated sizes). Shared across nested extraction.
#[derive(Debug, Clone)]
pub struct Budget {
    caps: Caps,
    written: u64,
    entries: u64,
    /// Free space we may use (see `space::write_limit`), if known.
    disk_limit: Option<u64>,
}

impl Budget {
    pub fn new(caps: Caps) -> Self {
        Budget { caps, written: 0, entries: 0, disk_limit: None }
    }

    /// Also stop before the output disk drops below the free-space margin.
    pub fn with_disk_limit(mut self, limit: Option<u64>) -> Self {
        self.disk_limit = limit;
        self
    }

    /// Declared total vs. the disk limit (pre-check, for archives with an index).
    pub fn check_declared(&self, declared: u64) -> Result<(), SafetyError> {
        match self.disk_limit {
            Some(limit) if declared > limit => Err(SafetyError::OutOfSpace { need: declared, limit }),
            _ => Ok(()),
        }
    }

    /// Call before writing each chunk. On error, stop and delete the partial entry.
    pub fn add_bytes(&mut self, n: u64) -> Result<(), SafetyError> {
        let next = self.written.saturating_add(n);
        if next > self.caps.max_total_bytes {
            return Err(SafetyError::TooLarge { declared: next, cap: self.caps.max_total_bytes });
        }
        if let Some(limit) = self.disk_limit
            && next > limit
        {
            return Err(SafetyError::OutOfSpace { need: next, limit });
        }
        self.written = next;
        Ok(())
    }

    /// Call once per entry, before creating it.
    pub fn add_entry(&mut self) -> Result<(), SafetyError> {
        if self.entries >= self.caps.max_entries {
            return Err(SafetyError::TooManyEntries {
                entries: self.entries + 1,
                cap: self.caps.max_entries,
            });
        }
        self.entries += 1;
        Ok(())
    }

    /// Ratio rule while streaming: `consumed` = compressed bytes read so far. Lets formats
    /// whose headers can't be pre-checked cheaply (tar.*, 7z, RAR) still enforce rule 1.
    pub fn check_ratio(&self, consumed: u64) -> Result<(), SafetyError> {
        if self.written > self.caps.ratio_floor_bytes {
            let ratio = self.written as f64 / consumed.max(1) as f64;
            if ratio > self.caps.max_ratio {
                return Err(SafetyError::RatioTooHigh { ratio, cap: self.caps.max_ratio });
            }
        }
        Ok(())
    }

    /// Bytes that may still be written (cap and disk limit).
    pub fn remaining(&self) -> u64 {
        let cap = self.caps.max_total_bytes.min(self.disk_limit.unwrap_or(u64::MAX));
        cap.saturating_sub(self.written)
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    pub fn entries(&self) -> u64 {
        self.entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(entries: u64, total: u64, archive: u64) -> Declared {
        Declared { entries, total_uncompressed: total, archive_bytes: archive }
    }

    #[test]
    fn precheck_rules() {
        let c = Caps::default();
        assert_eq!(precheck(&d(10, 5 * GB, GB), &c), Ok(()));
        assert!(matches!(precheck(&d(100_001, 10, 10), &c), Err(SafetyError::TooManyEntries { .. })));
        assert!(matches!(precheck(&d(1, 21 * GB, 20 * GB), &c), Err(SafetyError::TooLarge { .. })));
        // 10 MB -> 15 GB = 1500x
        assert!(matches!(precheck(&d(1, 15 * GB, 10_000_000), &c), Err(SafetyError::RatioTooHigh { .. })));
        // Small but highly compressible: under the floor, allowed.
        assert_eq!(precheck(&d(1, 1_000_000, 2_000), &c), Ok(()));
        // Empty archive file size must not divide by zero.
        assert!(precheck(&d(1, 2 * GB, 0), &c).is_err());
    }

    #[test]
    fn budget_catches_lying_headers() {
        let caps = Caps { max_total_bytes: 100, max_entries: 2, ..Caps::default() };
        let mut b = Budget::new(caps);
        b.add_entry().unwrap();
        b.add_bytes(60).unwrap();
        b.add_bytes(40).unwrap();
        assert!(b.add_bytes(1).is_err());
        assert_eq!(b.written(), 100);
        b.add_entry().unwrap();
        assert!(b.add_entry().is_err());
        assert!(b.add_bytes(u64::MAX).is_err());
    }

    #[test]
    fn streaming_ratio() {
        let caps = Caps { ratio_floor_bytes: 1000, max_ratio: 10.0, ..Caps::default() };
        let mut b = Budget::new(caps);
        b.add_bytes(900).unwrap();
        assert_eq!(b.check_ratio(1), Ok(()), "under the floor");
        b.add_bytes(1100).unwrap();
        assert_eq!(b.check_ratio(200), Ok(()));
        assert!(matches!(b.check_ratio(100), Err(SafetyError::RatioTooHigh { .. })));
        assert!(b.check_ratio(0).is_err());
        assert_eq!(b.remaining(), caps.max_total_bytes - 2000);
    }

    #[test]
    fn disk_limit_is_out_of_space_not_safety() {
        let mut b = Budget::new(Caps::default()).with_disk_limit(Some(100));
        assert_eq!(b.check_declared(101).unwrap_err().code(), crate::ErrorCode::OutOfSpace);
        b.add_bytes(100).unwrap();
        let e = b.add_bytes(1).unwrap_err();
        assert_eq!(e, SafetyError::OutOfSpace { need: 101, limit: 100 });
        assert_eq!(e.code(), crate::ErrorCode::OutOfSpace);
        assert_eq!(b.remaining(), 0);
        assert_eq!(
            SafetyError::TooManyEntries { entries: 1, cap: 0 }.code(),
            crate::ErrorCode::SafetyRefused
        );
    }

    #[test]
    fn caps_deserialize_with_defaults() {
        let c: Caps = serde_json::from_str(r#"{"max_ratio": 50}"#).unwrap();
        assert_eq!(c.max_ratio, 50.0);
        assert_eq!(c.max_entries, 100_000);
    }
}
