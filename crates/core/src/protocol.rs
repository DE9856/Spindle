//! Frontend <-> helper and helper <-> worker messages: NDJSON, one JSON object per line,
//! tagged by `"type"`. The first client message is always `hello`.

use crate::error::ErrorCode;
use crate::format::Format;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use ulid::Ulid;

/// Bump on any incompatible change. Versioned separately from the app (semver).
pub const PROTO_VERSION: u32 = 1;

/// Job identifier (ULID: sortable by creation time).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JobId(pub Ulid);

impl JobId {
    pub fn new() -> Self {
        JobId(Ulid::new())
    }
}

impl Default for JobId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A path that survives JSON without loss. Valid Unicode paths are plain strings;
/// anything else (non-UTF-8 bytes on Linux, lone surrogates on Windows) uses serde's
/// native `OsString` form. Both ends are the same binary, so the native form always matches.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WirePath(pub PathBuf);

impl Serialize for WirePath {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.0.to_str() {
            Some(p) => s.serialize_str(p),
            None => self.0.as_os_str().serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for WirePath {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Utf8(String),
            Native(OsString),
        }
        Ok(WirePath(match Repr::deserialize(d)? {
            Repr::Utf8(s) => PathBuf::from(s),
            Repr::Native(o) => PathBuf::from(o),
        }))
    }
}

impl From<PathBuf> for WirePath {
    fn from(p: PathBuf) -> Self {
        WirePath(p)
    }
}

impl From<&Path> for WirePath {
    fn from(p: &Path) -> Self {
        WirePath(p.to_path_buf())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Menu,
    App,
    Cli,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Convert,
    Extract,
    Compress,
    Tool,
}

/// One job as submitted. `target` is a format name (`jpg`, `tar.zst`) or a folder for
/// extraction; `tool`/`params` only for `op: tool`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobSpec {
    pub op: Op,
    pub inputs: Vec<WirePath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub options: serde_json::Map<String, serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<serde_json::Value>,
}

/// Helper -> worker: the single job a `spindle --worker` process runs (one JSON line on stdin).
/// For `convert`/`extract` exactly one input; for `compress` one or more.
/// Extraction options: `mode` (`"smart"` | `"folder"`), `into` (folder), `password`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerJob {
    pub job_id: JobId,
    #[serde(flatten)]
    pub job: JobSpec,
}

/// The Office host's note after starting its app (`spindle --worker --office <app>`), one
/// line on stdout: `{"office_started":{"pid":..,"owned":..}}`. The helper adds an owned
/// Office process to the host's Job Object, so it dies with the host (timeout, crash, helper
/// exit); `owned: false` (the user's own PowerPoint) is never touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficeStarted {
    pub pid: Option<u32>,
    pub owned: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficeNote {
    pub office_started: OfficeStarted,
}

/// Frontend -> helper.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        proto: u32,
        client: ClientKind,
    },
    /// `tag` (optional) comes back in the direct `accepted` reply, so a client that already
    /// subscribed can tell its reply from the broadcast `accepted` of other clients' jobs.
    Enqueue {
        jobs: Vec<JobSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
    },
    /// Cancel one job (`job_id`) or everything (`all: true`).
    Cancel {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job_id: Option<JobId>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        all: bool,
    },
    Subscribe,
    /// Targets for a MIME type (GNOME menu) or a file (helper detects by content).
    Targets {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<WirePath>,
    },
    Status,
    /// Delete finished jobs from the history (the app's History screen). The helper is the
    /// only writer of `history.db`; queued/running jobs stay. Replied to with `history_cleared`.
    ClearHistory,
    /// Read `settings.json` again and apply it to new jobs (the app saved it). Replied to with
    /// `settings_reloaded`.
    ReloadSettings,
    /// The app window gained or lost focus: while focused, the app's own jobs don't notify
    /// (it shows them). No reply; cleared when the connection closes.
    AppFocus {
        focused: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobState {
    Queued,
    Probing,
    Running,
    Finalizing,
    Done,
    Failed,
    Cancelled,
}

impl JobState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobStatus {
    pub job_id: JobId,
    pub state: JobState,
    pub inputs: Vec<WirePath>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f32>,
}

/// Helper -> frontend, and worker -> helper (worker sends only `progress`/`done`/`failed`/
/// `password_needed`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HelperMsg {
    /// Job ids in request order: one per input for convert/extract, one per compress job.
    /// `tag` echoes the request's tag in the direct reply; broadcasts have none.
    /// `inputs[i]`: the (first) input of job i, so a client can name the jobs of an expanded
    /// folder job.
    Accepted {
        job_ids: Vec<JobId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        inputs: Vec<WirePath>,
    },
    Progress {
        job_id: JobId,
        state: JobState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        percent: Option<f32>,
        /// Input bytes per second.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        speed: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        eta_s: Option<u64>,
    },
    Done {
        job_id: JobId,
        output: WirePath,
        duration_ms: u64,
        in_bytes: u64,
        out_bytes: u64,
        /// How it was done, e.g. `remux`, `encode:nvenc`, `libvips`.
        method: String,
        /// A GPU encoder that failed during the job (output made on the CPU); the helper
        /// stops offering it until the next probe.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gpu_failed: Option<String>,
    },
    Failed {
        job_id: JobId,
        code: ErrorCode,
        /// Always `code.sentence()`; sent so thin clients (menu) need no table.
        message: String,
        /// Technical detail for logs / "show details".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    PasswordNeeded {
        job_id: JobId,
        input: WirePath,
    },
    /// Worker -> helper only, reply to a convert job with `options.probe_only`: what the
    /// video conversion needs, so the helper queues it in the right pool (GPU/CPU encode or
    /// remux) and runs the shortest video first.
    Needs {
        job_id: JobId,
        /// The video stream is re-encoded (else stream-copied).
        encode: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_s: Option<f64>,
        /// Expected output size, for the free-space reservation.
        out_bytes: u64,
    },
    /// Reply to `targets`.
    Targets {
        targets: Vec<Format>,
    },
    /// Reply to `status`.
    Status {
        jobs: Vec<JobStatus>,
    },
    /// Reply to `cancel`: how many queued/running jobs were cancelled.
    Cancelled {
        count: usize,
    },
    /// Reply to `clear_history`: how many finished jobs were removed.
    HistoryCleared {
        count: usize,
    },
    /// Reply to `reload_settings`; `problem` says why the file was ignored (defaults apply).
    SettingsReloaded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        problem: Option<String>,
    },
    /// The request was bad (unknown type, wrong proto, missing hello) or refused (a folder
    /// job with no files or too many). `tag` echoes a tagged `enqueue`'s tag; `reason` names
    /// refusals a client can act on.
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<Refusal>,
    },
}

/// Why an `enqueue` was refused, when a client can do something about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    /// A folder job lists more than `MAX_FOLDER_FILES` files. The app asks the user, then
    /// resends with `options.many_files: true` (honoured for `client: app` only).
    TooManyFiles,
}

impl HelperMsg {
    /// A plain `error` reply (no tag, no reason).
    pub fn error(message: impl Into<String>) -> Self {
        HelperMsg::Error { message: message.into(), tag: None, reason: None }
    }

    pub fn failed(job_id: JobId, code: ErrorCode, detail: impl Into<Option<String>>) -> Self {
        HelperMsg::Failed { job_id, code, message: code.sentence().to_owned(), detail: detail.into() }
    }
}

/// Encode one message as an NDJSON line (with trailing `\n`).
pub fn to_line<T: Serialize>(msg: &T) -> String {
    let mut s = serde_json::to_string(msg).expect("protocol types always serialize");
    s.push('\n');
    s
}

/// Decode one NDJSON line (trailing newline optional).
pub fn from_line<'a, T: Deserialize<'a>>(line: &'a str) -> serde_json::Result<T> {
    serde_json::from_str(line.trim_end_matches(['\n', '\r']))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn round_trip<T: Serialize + for<'de> Deserialize<'de> + PartialEq + fmt::Debug>(v: &T) {
        let line = to_line(v);
        assert_eq!(line.matches('\n').count(), 1, "one line: {line}");
        assert_eq!(&from_line::<T>(&line).unwrap(), v);
    }

    #[test]
    fn wire_format_matches_spec() {
        let hello: ClientMsg = from_line(r#"{"type":"hello","proto":1,"client":"menu"}"#).unwrap();
        assert_eq!(hello, ClientMsg::Hello { proto: 1, client: ClientKind::Menu });

        let enq: ClientMsg = from_line(
            r#"{"type":"enqueue","jobs":[{"op":"convert","inputs":["/home/u/a b.png"],"target":"jpg"}]}"#,
        )
        .unwrap();
        let ClientMsg::Enqueue { jobs, tag: None } = enq else { panic!() };
        assert_eq!(jobs[0].op, Op::Convert);
        assert_eq!(jobs[0].inputs[0].0, Path::new("/home/u/a b.png"));
        assert!(jobs[0].options.is_empty());

        assert_eq!(
            from_line::<ClientMsg>(r#"{"type":"cancel","all":true}"#).unwrap(),
            ClientMsg::Cancel { job_id: None, all: true }
        );

        let id = JobId::new();
        let failed = serde_json::to_value(HelperMsg::failed(id, ErrorCode::OutOfSpace, None)).unwrap();
        assert_eq!(
            failed,
            json!({"type":"failed","job_id":id.to_string(),"code":"out_of_space","message":"There isn't enough free disk space."})
        );
    }

    #[test]
    fn round_trips() {
        let id = JobId::new();
        round_trip(&ClientMsg::Hello { proto: PROTO_VERSION, client: ClientKind::Cli });
        round_trip(&ClientMsg::Subscribe);
        round_trip(&ClientMsg::Status);
        round_trip(&ClientMsg::ClearHistory);
        round_trip(&ClientMsg::ReloadSettings);
        round_trip(&ClientMsg::AppFocus { focused: true });
        round_trip(&ClientMsg::Cancel { job_id: Some(id), all: false });
        round_trip(&ClientMsg::Targets { mime: Some("image/png".into()), path: None });
        let mut options = serde_json::Map::new();
        options.insert("quality".into(), json!(80));
        round_trip(&ClientMsg::Enqueue {
            tag: Some("t1".into()),
            jobs: vec![JobSpec {
                op: Op::Tool,
                inputs: vec![PathBuf::from("C:\\Users\\दीपेश\\😀 clip.mp4").into()],
                target: None,
                options,
                tool: Some("trim".into()),
                params: Some(json!({"start": 1.5, "end": 9})),
            }],
        });
        round_trip(&HelperMsg::Accepted { job_ids: vec![id, JobId::new()], tag: None, inputs: vec![] });
        round_trip(&HelperMsg::Accepted {
            job_ids: vec![id],
            tag: Some("t1".into()),
            inputs: vec![PathBuf::from("/x/a.png").into()],
        });
        round_trip(&HelperMsg::Progress {
            job_id: id,
            state: JobState::Running,
            percent: Some(42.5),
            speed: Some(1.0e6),
            eta_s: Some(3),
        });
        round_trip(&HelperMsg::Done {
            job_id: id,
            output: PathBuf::from("/x/a.jpg").into(),
            duration_ms: 12,
            in_bytes: 100,
            out_bytes: 50,
            method: "libvips".into(),
            gpu_failed: Some("h264_qsv".into()),
        });
        round_trip(&HelperMsg::failed(id, ErrorCode::SafetyRefused, Some("ratio 900x".into())));
        round_trip(&HelperMsg::PasswordNeeded { job_id: id, input: PathBuf::from("/x/a.zip").into() });
        round_trip(&HelperMsg::Targets { targets: vec![Format::Jpeg, Format::WebP] });
        round_trip(&HelperMsg::Status {
            jobs: vec![JobStatus { job_id: id, state: JobState::Queued, inputs: vec![], percent: None }],
        });
        round_trip(&HelperMsg::error("bad"));
        round_trip(&HelperMsg::Error {
            message: "too many".into(),
            tag: Some("t2".into()),
            reason: Some(Refusal::TooManyFiles),
        });
        assert_eq!(to_line(&HelperMsg::error("x")), "{\"type\":\"error\",\"message\":\"x\"}\n");
        round_trip(&HelperMsg::Cancelled { count: 3 });
        round_trip(&HelperMsg::HistoryCleared { count: 7 });
        round_trip(&HelperMsg::SettingsReloaded { problem: None });
        round_trip(&HelperMsg::SettingsReloaded { problem: Some("bad json".into()) });
        assert_eq!(
            to_line(&ClientMsg::ClearHistory),
            "{\"type\":\"clear_history\"}
"
        );
        round_trip(&HelperMsg::Needs { job_id: id, encode: true, duration_s: Some(1.5), out_bytes: 9 });
        let wj = WorkerJob {
            job_id: id,
            job: JobSpec {
                op: Op::Extract,
                inputs: vec![PathBuf::from("/x/a.zip").into()],
                target: None,
                options: serde_json::Map::new(),
                tool: None,
                params: None,
            },
        };
        round_trip(&wj);
        let flat: WorkerJob =
            from_line(&format!(r#"{{"job_id":"{id}","op":"convert","inputs":["/a.png"],"target":"jpg"}}"#))
                .unwrap();
        assert_eq!(flat.job.target.as_deref(), Some("jpg"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_are_lossless() {
        use std::os::unix::ffi::OsStrExt;
        let p = WirePath(PathBuf::from(std::ffi::OsStr::from_bytes(b"/tmp/caf\xE9.png")));
        round_trip(&p);
        assert!(to_line(&p).starts_with('{'), "non-UTF-8 uses the native form");
    }

    #[test]
    fn rejects_garbage() {
        assert!(from_line::<ClientMsg>(r#"{"type":"format_c"}"#).is_err());
        assert!(from_line::<ClientMsg>("not json").is_err());
        assert!(from_line::<HelperMsg>(r#"{"type":"done","job_id":"nope"}"#).is_err());
    }
}
