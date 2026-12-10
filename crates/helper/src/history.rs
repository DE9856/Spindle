//! Job history (`CLAUDE.md`: SQLite via `rusqlite` bundled) in `<state dir>/history.db`.
//!
//! One row per job, plus the `.part`/staging paths workers announced while running. After a
//! helper crash, `recover` marks unfinished jobs failed (no auto-retry) and returns their
//! leftover paths for deletion. History is best effort: a failing database never fails a job.

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use spindle_core::protocol::{HelperMsg, JobId, JobSpec, WirePath};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Rows kept after pruning at startup.
pub const KEEP: usize = 5000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    id          TEXT PRIMARY KEY,
    created_ms  INTEGER NOT NULL,
    finished_ms INTEGER,
    op          TEXT NOT NULL,
    inputs      TEXT NOT NULL,   -- JSON array of protocol paths (lossless)
    target      TEXT,
    state       TEXT NOT NULL,   -- queued | running | done | failed | cancelled
    output      TEXT,            -- JSON protocol path
    method      TEXT,
    code        TEXT,
    detail      TEXT,
    in_bytes    INTEGER,
    out_bytes   INTEGER,
    duration_ms INTEGER
);
CREATE INDEX IF NOT EXISTS jobs_created ON jobs(created_ms);
CREATE TABLE IF NOT EXISTS partials (
    job_id TEXT NOT NULL,
    path   TEXT NOT NULL         -- JSON protocol path
);
";

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn path_json(p: &WirePath) -> String {
    serde_json::to_string(p).expect("paths serialize")
}

fn path_from(s: &str) -> Option<WirePath> {
    serde_json::from_str(s).ok()
}

/// One history row, as `spindle history --json` prints it.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub id: String,
    pub created_ms: i64,
    pub finished_ms: Option<i64>,
    pub op: String,
    pub inputs: Vec<WirePath>,
    pub target: Option<String>,
    pub state: String,
    pub output: Option<WirePath>,
    pub method: Option<String>,
    pub code: Option<String>,
    pub detail: Option<String>,
    pub in_bytes: Option<i64>,
    pub out_bytes: Option<i64>,
    pub duration_ms: Option<i64>,
}

pub struct History {
    conn: Mutex<Connection>,
}

/// Which finished jobs a History page shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Done,
    /// Failed or cancelled.
    NotDone,
}

impl Filter {
    fn states(self) -> &'static str {
        match self {
            Filter::All => "('done', 'failed', 'cancelled', 'queued', 'running')",
            Filter::Done => "('done')",
            Filter::NotDone => "('failed', 'cancelled')",
        }
    }
}

const COLUMNS: &str = "id, created_ms, finished_ms, op, inputs, target, state, output, method, code, detail,
                       in_bytes, out_bytes, duration_ms";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        created_ms: r.get(1)?,
        finished_ms: r.get(2)?,
        op: r.get(3)?,
        inputs: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
        target: r.get(5)?,
        state: r.get(6)?,
        output: r.get::<_, Option<String>>(7)?.and_then(|s| path_from(&s)),
        method: r.get(8)?,
        code: r.get(9)?,
        detail: r.get(10)?,
        in_bytes: r.get(11)?,
        out_bytes: r.get(12)?,
        duration_ms: r.get(13)?,
    })
}

fn warn(what: &str, e: rusqlite::Error) {
    eprintln!("spindle history: {what}: {e}");
}

impl History {
    pub fn open(path: &Path) -> rusqlite::Result<History> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        conn.execute_batch(SCHEMA)?;
        Ok(History { conn: Mutex::new(conn) })
    }

    /// For readers (the app's History screen): never writes, never creates the file, so the
    /// helper stays the only writer. Reads see the helper's committed rows (WAL).
    pub fn open_read_only(path: &Path) -> rusqlite::Result<History> {
        use rusqlite::OpenFlags;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        Ok(History { conn: Mutex::new(conn) })
    }

    fn with<T>(&self, what: &str, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Option<T> {
        let conn = self.conn.lock().unwrap_or_else(|p| p.into_inner());
        f(&conn).map_err(|e| warn(what, e)).ok()
    }

    pub fn queued(&self, id: JobId, spec: &JobSpec) {
        let op = serde_json::to_value(spec.op)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let inputs = serde_json::to_string(&spec.inputs).expect("paths serialize");
        self.with("insert", |c| {
            c.execute(
                "INSERT OR REPLACE INTO jobs (id, created_ms, op, inputs, target, state) VALUES (?1, ?2, ?3, ?4, ?5, 'queued')",
                params![id.to_string(), now_ms(), op, inputs, spec.target],
            )
        });
    }

    pub fn running(&self, id: JobId) {
        self.with("running", |c| {
            c.execute("UPDATE jobs SET state = 'running' WHERE id = ?1", params![id.to_string()])
        });
    }

    pub fn partial(&self, id: JobId, path: &Path) {
        let p = path_json(&WirePath(path.to_path_buf()));
        self.with("partial", |c| {
            c.execute("INSERT INTO partials (job_id, path) VALUES (?1, ?2)", params![id.to_string(), p])
        });
    }

    /// Record a `done` / `failed` event; the job's partial paths are no longer needed.
    pub fn finished(&self, msg: &HelperMsg) {
        let (id, state, output, method, code, detail, in_b, out_b, dur) = match msg {
            HelperMsg::Done { job_id, output, method, in_bytes, out_bytes, duration_ms, .. } => (
                *job_id,
                "done",
                Some(path_json(output)),
                Some(method.clone()),
                None,
                None,
                Some(*in_bytes as i64),
                Some(*out_bytes as i64),
                Some(*duration_ms as i64),
            ),
            HelperMsg::Failed { job_id, code, detail, .. } => {
                let state = if code.as_str() == "cancelled" { "cancelled" } else { "failed" };
                (*job_id, state, None, None, Some(code.as_str().to_owned()), detail.clone(), None, None, None)
            }
            _ => return,
        };
        let id = id.to_string();
        self.with("finish", |c| {
            c.execute(
                "UPDATE jobs SET state = ?2, finished_ms = ?3, output = ?4, method = ?5, code = ?6, detail = ?7,
                    in_bytes = ?8, out_bytes = ?9, duration_ms = ?10 WHERE id = ?1",
                params![id, state, now_ms(), output, method, code, detail, in_b, out_b, dur],
            )?;
            c.execute("DELETE FROM partials WHERE job_id = ?1", params![id])
        });
    }

    /// After a helper crash: mark unfinished jobs failed and return their leftover paths.
    pub fn recover(&self) -> Vec<PathBuf> {
        self.with("recover", |c| {
            let mut stmt = c.prepare(
                "SELECT p.path FROM partials p JOIN jobs j ON j.id = p.job_id WHERE j.state IN ('queued', 'running')",
            )?;
            let paths: Vec<PathBuf> =
                stmt.query_map([], |r| r.get::<_, String>(0))?.filter_map(|r| r.ok()).filter_map(|s| path_from(&s)).map(|p| p.0).collect();
            c.execute(
                "UPDATE jobs SET state = 'failed', code = 'worker_crash', finished_ms = ?1,
                    detail = 'helper stopped while the job was running' WHERE state IN ('queued', 'running')",
                params![now_ms()],
            )?;
            c.execute("DELETE FROM partials", [])?;
            Ok(paths)
        })
        .unwrap_or_default()
    }

    /// Keep only the newest `keep` jobs.
    pub fn prune(&self, keep: usize) {
        self.with("prune", |c| {
            c.execute(
                "DELETE FROM jobs WHERE id NOT IN (SELECT id FROM jobs ORDER BY created_ms DESC LIMIT ?1)",
                params![keep as i64],
            )
        });
    }

    /// Newest first.
    pub fn recent(&self, limit: usize) -> Vec<Row> {
        self.page(Filter::All, 0, limit)
    }

    /// Rows `offset..offset + limit` of `filter`, newest first.
    pub fn page(&self, filter: Filter, offset: usize, limit: usize) -> Vec<Row> {
        self.with("read", |c| {
            let sql = format!(
                "SELECT {COLUMNS} FROM jobs WHERE state IN {} ORDER BY created_ms DESC, rowid DESC LIMIT ?1 OFFSET ?2",
                filter.states()
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params![limit as i64, offset as i64], row)?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
        .unwrap_or_default()
    }

    /// How many rows `filter` has.
    pub fn count(&self, filter: Filter) -> usize {
        self.with("read", |c| {
            let sql = format!("SELECT COUNT(*) FROM jobs WHERE state IN {}", filter.states());
            c.query_row(&sql, [], |r| r.get::<_, i64>(0))
        })
        .map_or(0, |n| n as usize)
    }

    /// Delete finished jobs (done, failed, cancelled); queued/running ones stay. Returns how
    /// many went.
    pub fn clear_finished(&self) -> usize {
        self.with("clear", |c| {
            c.execute("DELETE FROM jobs WHERE state IN ('done', 'failed', 'cancelled')", [])
        })
        .unwrap_or(0)
    }

    pub fn state_of(&self, id: JobId) -> Option<String> {
        self.with("read", |c| {
            c.query_row("SELECT state FROM jobs WHERE id = ?1", params![id.to_string()], |r| r.get(0))
                .optional()
        })
        .flatten()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spindle_core::ErrorCode;
    use spindle_core::protocol::Op;

    fn spec(input: &str) -> JobSpec {
        JobSpec {
            op: Op::Convert,
            inputs: vec![PathBuf::from(input).into()],
            target: Some("jpg".into()),
            options: Default::default(),
            tool: None,
            params: None,
        }
    }

    #[test]
    fn lifecycle_and_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let h = History::open(&tmp.path().join("h/history.db")).unwrap();
        let (a, b) = (JobId::new(), JobId::new());
        h.queued(a, &spec("/x/a.png"));
        h.queued(b, &spec("/x/à¤¨à¤®à¤¸à¥à¤¤à¥‡.png"));
        h.running(a);
        h.partial(a, Path::new("/x/a.jpg.part"));
        h.partial(b, Path::new("/x/b.part"));
        h.finished(&HelperMsg::Done {
            job_id: b,
            output: PathBuf::from("/x/b.jpg").into(),
            duration_ms: 5,
            in_bytes: 10,
            out_bytes: 7,
            method: "libvips".into(),
            gpu_failed: None,
        });
        assert_eq!(h.state_of(b).as_deref(), Some("done"));
        // "Crash": a is still running; recovery returns only its leftover.
        let left = h.recover();
        assert_eq!(left, [PathBuf::from("/x/a.jpg.part")]);
        let rows = h.recent(10);
        let ra = rows.iter().find(|r| r.id == a.to_string()).unwrap();
        assert_eq!((ra.state.as_str(), ra.code.as_deref()), ("failed", Some("worker_crash")));
        let rb = rows.iter().find(|r| r.id == b.to_string()).unwrap();
        assert_eq!(rb.inputs[0].0, PathBuf::from("/x/à¤¨à¤®à¤¸à¥à¤¤à¥‡.png"));
        assert_eq!(rb.output.as_ref().unwrap().0, PathBuf::from("/x/b.jpg"));
        assert!(h.recover().is_empty(), "second recovery finds nothing");
    }

    #[test]
    fn cancelled_and_pruning() {
        let tmp = tempfile::tempdir().unwrap();
        let h = History::open(&tmp.path().join("history.db")).unwrap();
        let ids: Vec<JobId> = (0..10).map(|_| JobId::new()).collect();
        for id in &ids {
            h.queued(*id, &spec("/x/a.png"));
        }
        h.finished(&HelperMsg::failed(ids[0], ErrorCode::Cancelled, Some("kept 3 of 9".into())));
        assert_eq!(h.state_of(ids[0]).as_deref(), Some("cancelled"));
        h.prune(4);
        assert_eq!(h.recent(100).len(), 4);
    }

    /// The app's reader: read-only, filtered pages, sees the writer's rows; clearing keeps
    /// unfinished jobs.
    #[test]
    fn read_only_pages_filters_and_clearing() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("history.db");
        assert!(History::open_read_only(&path).is_err(), "never creates the file");
        let h = History::open(&path).unwrap();
        let ids: Vec<JobId> = (0..6).map(|_| JobId::new()).collect();
        for (i, id) in ids.iter().enumerate() {
            h.queued(*id, &spec(&format!("/x/{i}.png")));
        }
        for id in &ids[..3] {
            h.finished(&HelperMsg::Done {
                job_id: *id,
                output: PathBuf::from("/x/o.jpg").into(),
                duration_ms: 1,
                in_bytes: 1,
                out_bytes: 1,
                method: "libvips".into(),
                gpu_failed: None,
            });
        }
        h.finished(&HelperMsg::failed(ids[3], ErrorCode::CorruptFile, None));
        h.finished(&HelperMsg::failed(ids[4], ErrorCode::Cancelled, None));
        // ids[5] still queued.
        let r = History::open_read_only(&path).unwrap();
        assert_eq!((r.count(Filter::All), r.count(Filter::Done), r.count(Filter::NotDone)), (6, 3, 2));
        let newest: Vec<String> = r.page(Filter::All, 0, 2).into_iter().map(|row| row.id).collect();
        assert_eq!(newest, [ids[5].to_string(), ids[4].to_string()], "newest first");
        assert_eq!(r.page(Filter::All, 4, 10).len(), 2, "offset pages");
        assert!(r.page(Filter::NotDone, 0, 10).iter().all(|row| row.state != "done"));
        // A write through the reader fails (and is only logged).
        assert_eq!(r.clear_finished(), 0);
        assert_eq!(h.clear_finished(), 5);
        assert_eq!(r.count(Filter::All), 1, "the queued job stays; the reader sees the change");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_round_trip() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let h = History::open(&tmp.path().join("history.db")).unwrap();
        let id = JobId::new();
        let raw = PathBuf::from(std::ffi::OsStr::from_bytes(b"/x/caf\xE9.png"));
        h.queued(id, &JobSpec { inputs: vec![raw.clone().into()], ..spec("/unused") });
        assert_eq!(h.recent(1)[0].inputs[0].0, raw);
    }
}
