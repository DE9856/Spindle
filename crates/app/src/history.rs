//! The History screen's data: pages of `history.db`, read-only (the helper is its only
//! writer; clearing goes through it), turned into display rows. No Slint here: unit-tested.

use crate::jobs;
use spindle_core::ErrorCode;
use spindle_helper::history::{Filter, History, Row};
use std::path::{Path, PathBuf};

/// Rows loaded per "Show more".
pub const PAGE: usize = 100;

/// One row as the screen shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub name: String,
    /// "→ JPG", "Extract", "Compress → ZIP".
    pub what: String,
    /// "5 min ago", "2026-11-03".
    pub when: String,
    /// "Done · 2.0 MB", the failure's fixed sentence, "Cancelled · kept 3 of 10 files".
    pub outcome: String,
    pub failed: bool,
    pub output: Option<PathBuf>,
    /// Open with the default app: only conversions (a format Spindle wrote) and folders,
    /// never a file hoisted out of an archive (it could be a program).
    pub can_open: bool,
    /// Hover text: full input and output paths (`jobs::tip`).
    pub tip: String,
}

/// The loaded part of the history for one filter.
pub struct View {
    db_path: Option<PathBuf>,
    db: Option<History>,
    pub filter: Filter,
    pub rows: Vec<Row>,
    pub total: usize,
}

impl View {
    pub fn new(db_path: Option<PathBuf>) -> View {
        View { db_path, db: None, filter: Filter::All, rows: Vec::new(), total: 0 }
    }

    /// The helper's database, opened read-only once it exists.
    fn db(&mut self) -> Option<&History> {
        if self.db.is_none() {
            let path = self.db_path.as_deref().filter(|p| p.exists())?;
            self.db = History::open_read_only(path).ok();
        }
        self.db.as_ref()
    }

    /// Load the first page again (screen opened, filter changed, jobs finished, cleared),
    /// keeping as many rows as were shown (so "Show more" isn't undone by a refresh).
    pub fn reload(&mut self) {
        let want = self.rows.len().max(PAGE);
        let filter = self.filter;
        let (rows, total) = match self.db() {
            Some(db) => (db.page(filter, 0, want), db.count(filter)),
            None => (Vec::new(), 0),
        };
        (self.rows, self.total) = (rows, total);
    }

    pub fn set_filter(&mut self, filter: Filter) {
        self.filter = filter;
        self.rows.clear();
        self.reload();
    }

    /// The next page; returns whether anything was added.
    pub fn more(&mut self) -> bool {
        let (filter, offset) = (self.filter, self.rows.len());
        let Some(db) = self.db() else { return false };
        let next = db.page(filter, offset, PAGE);
        let added = !next.is_empty();
        self.rows.extend(next);
        added
    }

    pub fn has_more(&self) -> bool {
        self.rows.len() < self.total
    }
}

/// The filter dropdown, in order.
pub const FILTERS: [(Filter, &str); 3] =
    [(Filter::All, "All"), (Filter::Done, "Done"), (Filter::NotDone, "Failed or cancelled")];

pub fn entry(row: &Row, now_ms: i64) -> Entry {
    let input = row.inputs.first().map(|p| p.0.as_path()).unwrap_or(Path::new(""));
    let name = match row.inputs.len() {
        0 => "…".to_owned(),
        1 => file_name(input),
        n => format!("{} and {} more", file_name(input), n - 1),
    };
    let target = row.target.as_deref().map(str::to_uppercase);
    let what = match (row.op.as_str(), target) {
        ("convert", Some(t)) => format!("→ {t}"),
        ("extract", _) => "Extract".into(),
        ("compress", Some(t)) => format!("Compress → {t}"),
        (op, _) => op.to_owned(),
    };
    let code = row.code.as_deref().and_then(|c| serde_json::from_value::<ErrorCode>(c.into()).ok());
    let outcome = match row.state.as_str() {
        "done" => format!("Done · {}", jobs::bytes(row.out_bytes.unwrap_or(0).max(0) as u64)),
        "queued" | "running" => "Not finished yet".into(),
        "cancelled" => match row.detail.as_deref().and_then(|d| d.find("kept ").map(|i| &d[i..])) {
            Some(kept) => format!("Cancelled · {kept}"),
            None => ErrorCode::Cancelled.sentence().into(),
        },
        _ => code.map_or_else(|| "Failed".to_owned(), |c| c.sentence().to_owned()),
    };
    let output = row.output.as_ref().map(|p| p.0.clone()).filter(|_| row.state == "done");
    let can_open = output.as_deref().is_some_and(|o| row.op == "convert" || o.is_dir());
    Entry {
        name,
        what,
        when: when(row.finished_ms.unwrap_or(row.created_ms), now_ms),
        outcome,
        failed: row.state == "failed",
        tip: jobs::tip(row.inputs.iter().map(|p| p.0.as_path()), output.as_deref()),
        output,
        can_open,
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(|| p.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
}

/// "just now", "5 min ago", "3 h ago", "2 days ago", then the date (UTC; no time zone data
/// without a dependency, and a day either way is fine this far back).
pub fn when(at_ms: i64, now_ms: i64) -> String {
    let s = (now_ms - at_ms).max(0) / 1000;
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86_400 => format!("{} h ago", s / 3600),
        86_400..172_800 => "yesterday".into(),
        172_800..604_800 => format!("{} days ago", s / 86_400),
        _ => date(at_ms),
    }
}

/// `YYYY-MM-DD` (UTC) of a Unix time in ms (Howard Hinnant's civil-from-days).
fn date(ms: i64) -> String {
    let z = ms.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spindle_core::protocol::{HelperMsg, JobId, JobSpec, Op};

    fn spec(op: Op, inputs: &[&str], target: Option<&str>) -> JobSpec {
        JobSpec {
            op,
            inputs: inputs.iter().map(|p| PathBuf::from(p).into()).collect(),
            target: target.map(Into::into),
            options: Default::default(),
            tool: None,
            params: None,
        }
    }

    fn done(id: JobId, output: &Path, out_bytes: u64) -> HelperMsg {
        HelperMsg::Done {
            job_id: id,
            output: output.to_path_buf().into(),
            duration_ms: 1,
            in_bytes: 1,
            out_bytes,
            method: "libvips".into(),
            gpu_failed: None,
        }
    }

    /// A DB seeded through the helper's own writer, read the way the app does.
    #[test]
    fn reads_a_seeded_database() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("history.db");
        let mut view = View::new(Some(path.clone()));
        view.reload();
        assert_eq!((view.rows.len(), view.total), (0, 0), "no DB yet: empty, nothing created");
        assert!(!path.exists());

        let w = History::open(&path).unwrap();
        let out_dir = tmp.path().join("photos (1)");
        std::fs::create_dir(&out_dir).unwrap();
        let jpg = tmp.path().join("a.jpg");
        let (conv, ext, hoisted, bad, cancelled) =
            (JobId::new(), JobId::new(), JobId::new(), JobId::new(), JobId::new());
        w.queued(conv, &spec(Op::Convert, &["/x/a.png"], Some("jpg")));
        w.finished(&done(conv, &jpg, 2048));
        w.queued(ext, &spec(Op::Extract, &["/x/photos.zip"], None));
        w.finished(&done(ext, &out_dir, 9));
        w.queued(hoisted, &spec(Op::Extract, &["/x/setup.zip"], None));
        w.finished(&done(hoisted, &tmp.path().join("setup.exe"), 9));
        w.queued(bad, &spec(Op::Convert, &["/x/b.png"], Some("webp")));
        w.finished(&HelperMsg::failed(bad, ErrorCode::CorruptFile, Some("bad header".into())));
        w.queued(cancelled, &spec(Op::Extract, &["/x/big.zip"], None));
        w.finished(&HelperMsg::failed(
            cancelled,
            ErrorCode::Cancelled,
            Some("kept 3 of 10 files in /x/big".into()),
        ));

        view.reload();
        assert_eq!(view.total, 5);
        let now = now_ms();
        let e: Vec<Entry> = view.rows.iter().map(|r| entry(r, now)).collect();
        // Newest first.
        assert_eq!(e[0].outcome, "Cancelled · kept 3 of 10 files in /x/big");
        assert_eq!((e[0].name.as_str(), e[0].what.as_str()), ("big.zip", "Extract"));
        assert_eq!((e[1].outcome.as_str(), e[1].failed), (ErrorCode::CorruptFile.sentence(), true));
        assert_eq!(e[1].what, "→ WEBP");
        assert!(!e[2].can_open && e[2].output.is_some(), "a file hoisted from an archive is never opened");
        assert!(e[3].can_open, "an extracted folder opens in the file manager");
        assert_eq!((e[4].outcome.as_str(), e[4].can_open), ("Done · 2.0 KB", true));
        assert_eq!(e[4].output.as_deref(), Some(jpg.as_path()));
        assert_eq!(e[4].when, "just now");

        view.set_filter(Filter::Done);
        assert_eq!((view.rows.len(), view.total), (3, 3));
        view.set_filter(Filter::NotDone);
        assert_eq!(view.total, 2);
    }

    #[test]
    fn pages_and_reload_keep_what_is_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("history.db");
        let w = History::open(&path).unwrap();
        for i in 0..(PAGE + 30) {
            let id = JobId::new();
            w.queued(id, &spec(Op::Convert, &[&format!("/x/{i}.png")], Some("jpg")));
            w.finished(&done(id, Path::new("/x/o.jpg"), 1));
        }
        let mut view = View::new(Some(path));
        view.reload();
        assert_eq!((view.rows.len(), view.has_more()), (PAGE, true));
        assert!(view.more());
        assert_eq!((view.rows.len(), view.has_more()), (PAGE + 30, false));
        assert!(!view.more());
        view.reload();
        assert_eq!(view.rows.len(), PAGE + 30, "a refresh keeps the extra page");
    }

    #[test]
    fn times_and_names() {
        let day = 86_400_000;
        let now = 1_764_500_000_000; // 2025-11-30
        assert_eq!(when(now - 30_000, now), "just now");
        assert_eq!(when(now - 5 * 60_000, now), "5 min ago");
        assert_eq!(when(now - 3 * 3_600_000, now), "3 h ago");
        assert_eq!(when(now - day - 1000, now), "yesterday");
        assert_eq!(when(now - 3 * day, now), "3 days ago");
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(951_782_400_000), "2000-02-29");
        assert_eq!(date(1_764_460_800_000), "2025-11-30");

        let row = Row {
            id: String::new(),
            created_ms: 0,
            finished_ms: None,
            op: "compress".into(),
            inputs: vec![PathBuf::from("/x/a").into(), PathBuf::from("/x/b").into()],
            target: Some("zip".into()),
            state: "running".into(),
            output: None,
            method: None,
            code: None,
            detail: None,
            in_bytes: None,
            out_bytes: None,
            duration_ms: None,
        };
        let e = entry(&row, 0);
        assert_eq!(
            (e.name.as_str(), e.what.as_str(), e.outcome.as_str()),
            ("a and 1 more", "Compress → ZIP", "Not finished yet")
        );
    }
}
