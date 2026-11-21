//! Free-space pre-flight: size estimates (rules from `CLAUDE.md` "Paths + disk"), the safety
//! margin, and per-job reservations for batches that run in parallel.
//!
//! Estimates are deliberately coarse; the engines also enforce a hard write limit
//! (free space minus margin), so a wrong estimate can't fill the disk.

use crate::format::{Category, Format};
use thiserror::Error;

/// Always leave this much free (1 GB).
pub const MARGIN: u64 = 1_000_000_000;

#[derive(Debug, Error, PartialEq, Eq)]
#[error("needs about {need} bytes plus {margin} margin; {free} free")]
pub struct NotEnoughSpace {
    pub need: u64,
    pub free: u64,
    pub margin: u64,
}

/// What a job is about to do, with whatever is known before it runs.
#[derive(Debug, Clone, Copy)]
pub enum Job {
    /// Convert one file of `in_bytes`.
    Convert { from: Format, to: Format, in_bytes: u64 },
    /// Extract an archive; `declared` = uncompressed total from the headers, if known.
    Extract { in_bytes: u64, declared: Option<u64> },
    /// Pack files; `total` = sum of input sizes.
    Compress { total: u64 },
}

/// Targets that store samples/pixels uncompressed: can be many times the input.
fn uncompressed(f: Format) -> bool {
    matches!(f, Format::Wav | Format::Aiff | Format::Bmp | Format::Tiff)
}

/// Bytes a job will need on the output volume.
pub fn estimate(job: Job) -> u64 {
    let pad = |n: u64| n.saturating_add(n / 10); // +10%
    match job {
        Job::Convert { from, to, in_bytes } => {
            let remux =
                from.category() == Category::Video && to.category() == Category::Video && to != Format::Gif;
            if remux {
                pad(in_bytes) // remux = input (+10% for container overhead)
            } else if uncompressed(to) {
                in_bytes.saturating_mul(12) // e.g. MP3 -> WAV, JPEG -> BMP
            } else {
                in_bytes.saturating_mul(3) // small files = 3x input
            }
        }
        Job::Extract { in_bytes, declared } => declared.unwrap_or_else(|| in_bytes.saturating_mul(3)),
        Job::Compress { total } => total,
    }
}

/// Fail unless `need` fits in `free` with the margin kept.
pub fn check(need: u64, free: u64) -> Result<(), NotEnoughSpace> {
    if need.saturating_add(MARGIN) > free {
        return Err(NotEnoughSpace { need, free, margin: MARGIN });
    }
    Ok(())
}

/// Hard cap on bytes a job may write, given free space now: free minus the margin.
pub fn write_limit(free: u64) -> u64 {
    free.saturating_sub(MARGIN)
}

/// Space promised to jobs that are running at the same time on one volume.
/// The helper holds one per volume; a job reserves before it starts, releases when done.
#[derive(Debug, Default)]
pub struct Reservations {
    reserved: u64,
}

impl Reservations {
    pub const fn new() -> Self {
        Reservations { reserved: 0 }
    }

    /// Reserve `need` given the volume's current `free` space. On success the caller must
    /// `release` the same amount when the job ends (success or not).
    pub fn reserve(&mut self, need: u64, free: u64) -> Result<(), NotEnoughSpace> {
        let available = free.saturating_sub(self.reserved);
        check(need, available).map_err(|e| NotEnoughSpace { free: available, ..e })?;
        self.reserved = self.reserved.saturating_add(need);
        Ok(())
    }

    pub fn release(&mut self, need: u64) {
        self.reserved = self.reserved.saturating_sub(need);
    }

    pub fn reserved(&self) -> u64 {
        self.reserved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Format::*;

    const MB: u64 = 1_000_000;

    #[test]
    fn estimates_follow_the_rules() {
        assert_eq!(
            estimate(Job::Convert { from: Mkv, to: Mp4, in_bytes: 100 * MB }),
            110 * MB,
            "remux = input +10%"
        );
        assert_eq!(estimate(Job::Convert { from: Jpeg, to: WebP, in_bytes: 4 * MB }), 12 * MB, "3x input");
        assert_eq!(
            estimate(Job::Convert { from: Mp3, to: Wav, in_bytes: 5 * MB }),
            60 * MB,
            "uncompressed target"
        );
        assert_eq!(
            estimate(Job::Convert { from: Mp4, to: Gif, in_bytes: 10 * MB }),
            30 * MB,
            "GIF is not a remux"
        );
        assert_eq!(estimate(Job::Extract { in_bytes: 10 * MB, declared: Some(80 * MB) }), 80 * MB);
        assert_eq!(estimate(Job::Extract { in_bytes: 10 * MB, declared: None }), 30 * MB);
        assert_eq!(estimate(Job::Compress { total: 7 * MB }), 7 * MB);
        assert_eq!(estimate(Job::Convert { from: Png, to: Bmp, in_bytes: u64::MAX }), u64::MAX, "saturates");
    }

    #[test]
    fn margin_is_kept() {
        assert!(check(MB, MARGIN + MB).is_ok());
        assert_eq!(
            check(MB + 1, MARGIN + MB),
            Err(NotEnoughSpace { need: MB + 1, free: MARGIN + MB, margin: MARGIN })
        );
        assert!(check(0, MARGIN - 1).is_err(), "less than the margin free: nothing fits");
        assert_eq!(write_limit(MARGIN + 5), 5);
        assert_eq!(write_limit(3), 0);
    }

    #[test]
    fn batch_reservations_add_up() {
        let free = MARGIN + 100 * MB;
        let mut r = Reservations::default();
        r.reserve(60 * MB, free).unwrap();
        let e = r.reserve(60 * MB, free).unwrap_err();
        assert_eq!(e.free, MARGIN + 40 * MB, "second job sees what the first reserved");
        r.reserve(40 * MB, free).unwrap();
        assert_eq!(r.reserved(), 100 * MB);
        r.release(60 * MB);
        r.reserve(50 * MB, free).unwrap();
        r.release(u64::MAX);
        assert_eq!(r.reserved(), 0);
    }
}
