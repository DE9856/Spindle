//! The app's view of the helper's jobs, fed by helper events (no Slint, no I/O: unit-tested
//! on its own). `apply` returns which rows changed so the Slint model updates only those.

use spindle_core::ErrorCode;
use spindle_core::protocol::{HelperMsg, JobId, JobSpec, JobState, JobStatus, Op, Refusal};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub code: ErrorCode,
    /// The code's fixed sentence.
    pub message: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: JobId,
    /// The (first) input; empty until the helper names it.
    pub input: PathBuf,
    /// Target format, when this app asked for the job (other clients' jobs: unknown).
    pub target: Option<String>,
    /// What this app asked for, one input, without any password (to ask again / retry).
    /// `None` for other clients' jobs and files of a folder job.
    pub spec: Option<JobSpec>,
    pub state: JobState,
    pub percent: Option<f32>,
    /// Input bytes per second.
    pub speed: Option<f64>,
    pub eta_s: Option<u64>,
    pub output: Option<PathBuf>,
    pub method: Option<String>,
    pub in_bytes: u64,
    pub out_bytes: u64,
    pub failure: Option<Failure>,
    pub password_needed: bool,
    /// Marked failed because the connection to the helper was lost: if the helper turns out
    /// to still have the job (reconnect + `status`), it comes back to life.
    pub lost: bool,
}

impl Job {
    fn new(id: JobId) -> Self {
        Job {
            id,
            input: PathBuf::new(),
            target: None,
            spec: None,
            state: JobState::Queued,
            percent: None,
            speed: None,
            eta_s: None,
            output: None,
            method: None,
            in_bytes: 0,
            out_bytes: 0,
            failure: None,
            password_needed: false,
            lost: false,
        }
    }

    /// Final for good: later events can't change it (a lost job still can).
    fn settled(&self) -> bool {
        self.state.is_terminal() && !self.lost
    }

    /// Still queued or running: Cancel applies.
    pub fn cancellable(&self) -> bool {
        !self.state.is_terminal()
    }

    /// Failed or cancelled and we know what was asked (our own jobs, not files of a folder
    /// job or other clients' jobs): Retry sends the same spec again.
    pub fn retryable(&self) -> bool {
        matches!(self.state, JobState::Failed | JobState::Cancelled) && self.spec.is_some()
    }

    /// Done with something on disk to show.
    pub fn shown_output(&self) -> Option<&Path> {
        self.output.as_deref().filter(|_| self.state == JobState::Done)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Added(usize),
    Updated(usize),
    /// The helper reported an error not tied to a request of ours: show it.
    Error(String),
    /// The helper refused a request this app sent (tagged): nothing was queued. `jobs` is
    /// what was asked, to send again (e.g. with `many_files` once the user confirms).
    Refused {
        message: String,
        reason: Option<Refusal>,
        jobs: Vec<JobSpec>,
    },
    /// An extraction of ours needs a (different) password: ask, then `note_retry`.
    NeedsPassword(usize),
    /// Row `i` went away (rows after it move up by one); comes before changes to later rows.
    Removed(usize),
    /// The helper cleared the history (`count` rows).
    HistoryCleared(usize),
    /// The helper re-read the settings; `Some` = why the file was ignored.
    SettingsReloaded(Option<String>),
}

/// A tagged request until its reply arrives.
struct Noted {
    jobs: Vec<JobSpec>,
    /// A retry: its one new job takes over this job's row.
    replaces: Option<JobId>,
}

#[derive(Default)]
pub struct JobModel {
    jobs: Vec<Job>,
    index: HashMap<JobId, usize>,
    /// Requests sent with a tag, until the tagged `accepted` reply names their jobs.
    requests: HashMap<String, Noted>,
}

impl JobModel {
    pub fn jobs(&self) -> &[Job] {
        &self.jobs
    }

    pub fn get(&self, id: JobId) -> Option<&Job> {
        self.index.get(&id).map(|&i| &self.jobs[i])
    }

    /// Remember what an `enqueue` with `tag` asked for (the reply carries only ids + inputs).
    pub fn note_request(&mut self, tag: impl Into<String>, jobs: Vec<JobSpec>) {
        self.requests.insert(tag.into(), Noted { jobs, replaces: None });
    }

    /// Like `note_request` for a one-job retry of `old` (e.g. with a password): the new job
    /// reuses `old`'s row instead of adding one.
    pub fn note_retry(&mut self, tag: impl Into<String>, job: JobSpec, old: JobId) {
        self.requests.insert(tag.into(), Noted { jobs: vec![job], replaces: Some(old) });
    }

    /// Retry `old` (failed or cancelled) as a request tagged `tag`: the spec to send, which
    /// the new job's row replaces `old`'s with. `None` when it can't be retried.
    pub fn retry(&mut self, old: JobId, tag: impl Into<String>) -> Option<JobSpec> {
        let spec = self.get(old).filter(|j| j.retryable())?.spec.clone()?;
        self.note_retry(tag, spec.clone(), old);
        Some(spec)
    }

    /// Drop finished rows (done, failed, cancelled) except `keep` (e.g. one whose password
    /// dialog is open). Returns whether anything went: the UI then rebuilds its list.
    pub fn clear_finished(&mut self, keep: &[JobId]) -> bool {
        let before = self.jobs.len();
        self.jobs.retain(|j| !j.settled() || keep.contains(&j.id));
        self.index = self.jobs.iter().enumerate().map(|(k, j)| (j.id, k)).collect();
        self.jobs.len() != before
    }

    /// A retry's job `new` takes over `old`'s row. The broadcast `accepted` (and even
    /// progress) may have come first and given `new` a row of its own (always after `old`'s):
    /// that row moves into `old`'s place.
    fn take_over(&mut self, old: JobId, new: JobId, changes: &mut Vec<Change>) -> bool {
        let Some(&i) = self.index.get(&old) else { return false };
        let prev = self.jobs[i].clone();
        let mut job = match self.index.get(&new).copied() {
            Some(j) if j > i => {
                let job = self.jobs.remove(j);
                self.index = self.jobs.iter().enumerate().map(|(k, jb)| (jb.id, k)).collect();
                changes.push(Change::Removed(j));
                job
            }
            Some(_) => return false,
            None => Job::new(new),
        };
        if job.input.as_os_str().is_empty() {
            job.input = prev.input;
        }
        job.target = job.target.or(prev.target);
        job.spec = job.spec.or(prev.spec);
        self.index.remove(&old);
        self.index.insert(new, i);
        self.jobs[i] = job;
        changes.push(Change::Updated(i));
        true
    }

    fn entry(&mut self, id: JobId, changes: &mut Vec<Change>) -> usize {
        if let Some(&i) = self.index.get(&id) {
            push_once(changes, Change::Updated(i));
            return i;
        }
        let i = self.jobs.len();
        self.jobs.push(Job::new(id));
        self.index.insert(id, i);
        changes.push(Change::Added(i));
        i
    }

    pub fn apply(&mut self, msg: HelperMsg) -> Vec<Change> {
        let mut changes = Vec::new();
        match msg {
            HelperMsg::Accepted { job_ids, tag, inputs } => {
                let noted = tag.and_then(|t| self.requests.remove(&t));
                if let Some(Noted { replaces: Some(old), .. }) = &noted
                    && let [new] = job_ids[..]
                    && self.take_over(*old, new, &mut changes)
                {
                    return changes;
                }
                for (n, id) in job_ids.into_iter().enumerate() {
                    let i = self.entry(id, &mut changes);
                    let job = &mut self.jobs[i];
                    if job.input.as_os_str().is_empty()
                        && let Some(p) = inputs.get(n)
                    {
                        job.input = p.0.clone();
                    }
                    if let Some(noted) = &noted {
                        if job.target.is_none() {
                            job.target = target_for(&noted.jobs, &job.input);
                        }
                        if job.spec.is_none() {
                            job.spec = spec_for(&noted.jobs, &job.input);
                        }
                    }
                }
            }
            HelperMsg::Progress { job_id, state, percent, speed, eta_s } => {
                if self.get(job_id).is_some_and(Job::settled) {
                    return changes; // late progress after the final event
                }
                let i = self.entry(job_id, &mut changes);
                let job = &mut self.jobs[i];
                job.lost = false;
                job.failure = None;
                job.state = state;
                job.percent = percent.or(job.percent.filter(|_| !state.is_terminal()));
                job.speed = speed;
                job.eta_s = eta_s;
                if state != JobState::Queued {
                    job.password_needed = false;
                }
            }
            HelperMsg::Done {
                job_id,
                output,
                duration_ms: _,
                in_bytes,
                out_bytes,
                method,
                gpu_failed: _,
            } => {
                let i = self.entry(job_id, &mut changes);
                let job = &mut self.jobs[i];
                job.lost = false;
                job.failure = None;
                job.password_needed = false;
                job.state = JobState::Done;
                job.percent = Some(100.0);
                (job.speed, job.eta_s) = (None, None);
                job.output = Some(output.0);
                job.method = Some(method);
                (job.in_bytes, job.out_bytes) = (in_bytes, out_bytes);
            }
            HelperMsg::Failed { job_id, code, message, detail } => {
                let i = self.entry(job_id, &mut changes);
                let job = &mut self.jobs[i];
                job.lost = false;
                job.password_needed = false;
                job.state = if code == ErrorCode::Cancelled { JobState::Cancelled } else { JobState::Failed };
                (job.speed, job.eta_s) = (None, None);
                job.failure = Some(Failure { code, message, detail });
                if code == ErrorCode::PasswordRequired && is_extract(job) {
                    changes.push(Change::NeedsPassword(i));
                }
            }
            HelperMsg::PasswordNeeded { job_id, input } => {
                let i = self.entry(job_id, &mut changes);
                let job = &mut self.jobs[i];
                job.password_needed = true;
                if job.input.as_os_str().is_empty() {
                    job.input = input.0;
                }
                if is_extract(job) {
                    changes.push(Change::NeedsPassword(i));
                }
            }
            HelperMsg::Status { jobs } => {
                for s in jobs {
                    self.apply_status(s, &mut changes);
                }
            }
            HelperMsg::Error { message, tag, reason } => match tag.and_then(|t| self.requests.remove(&t)) {
                Some(noted) => changes.push(Change::Refused { message, reason, jobs: noted.jobs }),
                None => changes.push(Change::Error(message)),
            },
            HelperMsg::HistoryCleared { count } => changes.push(Change::HistoryCleared(count)),
            HelperMsg::SettingsReloaded { problem } => changes.push(Change::SettingsReloaded(problem)),
            // Replies with nothing to show (`cancelled` count, `targets`), worker-only `needs`.
            HelperMsg::Cancelled { .. } | HelperMsg::Targets { .. } | HelperMsg::Needs { .. } => {}
        }
        changes
    }

    /// A job the helper reports in `status` (on every (re)connect): adds jobs started before
    /// the app connected (menu, CLI) and revives ones wrongly marked lost.
    fn apply_status(&mut self, s: JobStatus, changes: &mut Vec<Change>) {
        if self.get(s.job_id).is_some_and(Job::settled) {
            return;
        }
        let i = self.entry(s.job_id, changes);
        let job = &mut self.jobs[i];
        if job.input.as_os_str().is_empty()
            && let Some(p) = s.inputs.first()
        {
            job.input = p.0.clone();
        }
        if job.lost && !s.state.is_terminal() {
            job.lost = false;
            job.failure = None;
        }
        job.state = s.state;
        job.percent = s.percent.or(job.percent);
    }

    /// The connection to the helper broke (it crashed or was killed): its unfinished jobs
    /// are failed, as the helper itself records them on its next start (no auto-retry).
    pub fn helper_lost(&mut self) -> Vec<Change> {
        let mut changes = Vec::new();
        for (i, job) in self.jobs.iter_mut().enumerate() {
            if job.state.is_terminal() {
                continue;
            }
            job.state = JobState::Failed;
            job.lost = true;
            job.password_needed = false;
            (job.speed, job.eta_s) = (None, None);
            let code = ErrorCode::WorkerCrash;
            job.failure = Some(Failure {
                code,
                message: code.sentence().to_owned(),
                detail: Some("lost the connection to the Spindle helper".into()),
            });
            changes.push(Change::Updated(i));
        }
        changes
    }
}

fn push_once(changes: &mut Vec<Change>, c: Change) {
    if !changes.contains(&c) {
        changes.push(c);
    }
}

/// The target of the request spec that produced a job for `input`: the spec naming that
/// input, or the folder spec it was expanded from; one shared target otherwise.
fn target_for(specs: &[JobSpec], input: &Path) -> Option<String> {
    let by_input = specs.iter().find(|s| {
        s.inputs.iter().any(|p| p.0 == input || (!input.as_os_str().is_empty() && input.starts_with(&p.0)))
    });
    if let Some(s) = by_input {
        return s.target.clone();
    }
    let first = specs.first()?.target.clone();
    specs.iter().all(|s| s.target == first).then_some(first).flatten()
}

/// The spec of ours that names `input` itself, narrowed to that one input, password removed
/// (never kept). Files of a folder job have none (their per-file options are the helper's).
fn spec_for(specs: &[JobSpec], input: &Path) -> Option<JobSpec> {
    let s = specs.iter().find(|s| s.inputs.iter().any(|p| p.0 == input))?;
    if s.options.contains_key("contents") {
        return None;
    }
    let mut one = s.clone();
    one.inputs.retain(|p| p.0 == input);
    one.options.remove("password");
    Some(one)
}

fn is_extract(job: &Job) -> bool {
    job.spec.as_ref().is_some_and(|s| s.op == Op::Extract)
}

/// One-line status for a row: progress, or the reason it ended.
pub fn summary(job: &Job) -> String {
    match job.state {
        JobState::Queued if job.password_needed => "Needs a password".into(),
        JobState::Queued => "Waiting".into(),
        JobState::Probing => "Checking".into(),
        JobState::Running => {
            let mut s = match job.percent {
                Some(p) => format!("{p:.0}%"),
                None => "Working".into(),
            };
            if let Some(b) = job.speed.filter(|b| *b > 0.0) {
                s.push_str(&format!(" · {}/s", bytes(b as u64)));
            }
            if let Some(eta) = job.eta_s {
                s.push_str(&format!(" · {} left", duration(eta)));
            }
            s
        }
        JobState::Finalizing => "Finishing".into(),
        JobState::Done => format!("Done · {}", bytes(job.out_bytes)),
        // A cancelled extraction keeps its finished files: "Cancelled · kept 3 of 10 files".
        JobState::Cancelled if kept(job).is_some() => {
            format!("Cancelled · {}", kept(job).unwrap_or_default())
        }
        JobState::Failed | JobState::Cancelled => match &job.failure {
            Some(f) => f.message.clone(),
            None if job.state == JobState::Cancelled => ErrorCode::Cancelled.sentence().to_owned(),
            None => "Failed".into(),
        },
    }
}

/// "kept 3 of 10 files" from a cancelled extraction's detail.
fn kept(job: &Job) -> Option<&str> {
    let detail = job.failure.as_ref()?.detail.as_deref()?;
    detail.find("kept ").map(|i| &detail[i..])
}

/// A row's hover text: the full paths its name stands for (inputs, at most 3, then the
/// output), one per line. Lists elide long names; this is where the whole path shows.
pub fn tip<'a>(inputs: impl IntoIterator<Item = &'a Path>, output: Option<&Path>) -> String {
    let inputs: Vec<&Path> = inputs.into_iter().filter(|p| !p.as_os_str().is_empty()).collect();
    let mut lines: Vec<String> = inputs.iter().take(3).map(|p| p.to_string_lossy().into_owned()).collect();
    if inputs.len() > 3 {
        lines.push(format!("and {} more", inputs.len() - 3));
    }
    if let Some(o) = output {
        lines.push(format!("→ {}", o.to_string_lossy()));
    }
    lines.join("\n")
}

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

pub fn duration(s: u64) -> String {
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tips_show_full_paths() {
        let p = |s: &str| PathBuf::from(s);
        let one = [p("/home/u/a very long name 😀.jpg")];
        assert_eq!(tip(one.iter().map(PathBuf::as_path), None), "/home/u/a very long name 😀.jpg");
        let out = p("/home/u/a.png");
        assert_eq!(tip([Path::new("/home/u/a.jpg")], Some(&out)), "/home/u/a.jpg\n→ /home/u/a.png");
        let many: Vec<PathBuf> = (1..=5).map(|i| p(&format!("/d/{i}"))).collect();
        assert_eq!(tip(many.iter().map(PathBuf::as_path), None), "/d/1\n/d/2\n/d/3\nand 2 more");
        assert_eq!(tip([Path::new("")], None), "");
    }
    use spindle_core::protocol::{Op, WirePath};

    fn spec(inputs: &[&str], target: &str) -> JobSpec {
        JobSpec {
            op: Op::Convert,
            inputs: inputs.iter().map(|p| WirePath(PathBuf::from(p))).collect(),
            target: Some(target.into()),
            options: Default::default(),
            tool: None,
            params: None,
        }
    }

    fn accepted(ids: &[JobId], tag: Option<&str>, inputs: &[&str]) -> HelperMsg {
        HelperMsg::Accepted {
            job_ids: ids.to_vec(),
            tag: tag.map(Into::into),
            inputs: inputs.iter().map(|p| WirePath(PathBuf::from(p))).collect(),
        }
    }

    fn progress(id: JobId, state: JobState, percent: Option<f32>) -> HelperMsg {
        HelperMsg::Progress { job_id: id, state, percent, speed: None, eta_s: None }
    }

    #[test]
    fn own_request_broadcast_then_reply() {
        let mut m = JobModel::default();
        let (a, b) = (JobId::new(), JobId::new());
        m.note_request("t1", vec![spec(&["/x/a.png", "/x/b.mov"], "webp")]);
        // The broadcast reaches subscribers before the direct reply.
        assert_eq!(
            m.apply(accepted(&[a, b], None, &["/x/a.png", "/x/b.mov"])),
            vec![Change::Added(0), Change::Added(1)]
        );
        assert_eq!(m.jobs()[0].target, None);
        assert_eq!(
            m.apply(accepted(&[a, b], Some("t1"), &["/x/a.png", "/x/b.mov"])),
            vec![Change::Updated(0), Change::Updated(1)]
        );
        assert_eq!(m.jobs()[1].target.as_deref(), Some("webp"));
        assert_eq!(m.jobs()[1].input, Path::new("/x/b.mov"));
        assert_eq!(m.jobs()[0].state, JobState::Queued);
        assert!(m.requests.is_empty(), "tag forgotten once answered");
    }

    #[test]
    fn folder_jobs_get_the_folder_specs_target() {
        let mut m = JobModel::default();
        let ids = [JobId::new(), JobId::new(), JobId::new()];
        m.note_request("t", vec![spec(&["/p/Photos"], "jpg"), spec(&["/p/song.flac"], "mp3")]);
        m.apply(accepted(&ids, Some("t"), &["/p/Photos/a.png", "/p/Photos/sub/b.heic", "/p/song.flac"]));
        let targets: Vec<_> = m.jobs().iter().map(|j| j.target.clone().unwrap()).collect();
        assert_eq!(targets, ["jpg", "jpg", "mp3"]);
    }

    #[test]
    fn progress_done_failed_cancelled() {
        let mut m = JobModel::default();
        let (a, b, c) = (JobId::new(), JobId::new(), JobId::new());
        m.apply(accepted(&[a, b, c], None, &["/a", "/b", "/c"]));
        m.apply(HelperMsg::Progress {
            job_id: a,
            state: JobState::Running,
            percent: Some(40.0),
            speed: Some(2.0 * 1024.0 * 1024.0),
            eta_s: Some(75),
        });
        assert_eq!(summary(m.get(a).unwrap()), "40% · 2.0 MB/s · 1 min 15 s left");
        assert_eq!(
            m.apply(HelperMsg::Done {
                job_id: a,
                output: WirePath(PathBuf::from("/a.jpg")),
                duration_ms: 5,
                in_bytes: 10,
                out_bytes: 2048,
                method: "libvips".into(),
                gpu_failed: None,
            }),
            vec![Change::Updated(0)]
        );
        let ja = m.get(a).unwrap();
        assert_eq!((ja.state, ja.percent, ja.speed), (JobState::Done, Some(100.0), None));
        assert_eq!(summary(ja), "Done · 2.0 KB");
        // A progress line racing past the final event changes nothing.
        assert!(m.apply(progress(a, JobState::Finalizing, None)).is_empty());
        assert_eq!(m.get(a).unwrap().state, JobState::Done);

        m.apply(HelperMsg::failed(b, ErrorCode::CorruptFile, Some("bad header".to_string())));
        assert_eq!(m.get(b).unwrap().state, JobState::Failed);
        assert_eq!(summary(m.get(b).unwrap()), ErrorCode::CorruptFile.sentence());
        m.apply(HelperMsg::failed(c, ErrorCode::Cancelled, None));
        assert_eq!(m.get(c).unwrap().state, JobState::Cancelled);
    }

    #[test]
    fn password_needed_then_running() {
        let mut m = JobModel::default();
        let a = JobId::new();
        m.apply(HelperMsg::PasswordNeeded { job_id: a, input: WirePath(PathBuf::from("/s.zip")) });
        let j = m.get(a).unwrap();
        assert!(j.password_needed);
        assert_eq!(j.input, Path::new("/s.zip"));
        assert_eq!(summary(j), "Needs a password");
        m.apply(progress(a, JobState::Running, Some(1.0)));
        assert!(!m.get(a).unwrap().password_needed);
    }

    #[test]
    fn helper_lost_fails_unfinished_jobs_and_status_revives() {
        let mut m = JobModel::default();
        let (a, b, c) = (JobId::new(), JobId::new(), JobId::new());
        m.apply(accepted(&[a, b, c], None, &["/a", "/b", "/c"]));
        m.apply(progress(a, JobState::Running, Some(50.0)));
        m.apply(HelperMsg::failed(c, ErrorCode::IoError, None));
        assert_eq!(m.helper_lost(), vec![Change::Updated(0), Change::Updated(1)]);
        for id in [a, b] {
            let j = m.get(id).unwrap();
            assert_eq!(j.state, JobState::Failed);
            assert_eq!(j.failure.as_ref().unwrap().code, ErrorCode::WorkerCrash);
        }
        assert_eq!(m.get(c).unwrap().failure.as_ref().unwrap().code, ErrorCode::IoError, "untouched");

        // Only the connection broke: the helper still has `a`, so it comes back; `b` stays failed.
        m.apply(HelperMsg::Status {
            jobs: vec![JobStatus {
                job_id: a,
                state: JobState::Running,
                inputs: vec![],
                percent: Some(60.0),
            }],
        });
        let ja = m.get(a).unwrap();
        assert_eq!((ja.state, ja.percent, ja.lost), (JobState::Running, Some(60.0), false));
        assert!(ja.failure.is_none());
        assert_eq!(m.get(b).unwrap().state, JobState::Failed);
        // Its final event still lands.
        m.apply(HelperMsg::failed(b, ErrorCode::Timeout, None));
        assert_eq!(m.get(b).unwrap().failure.as_ref().unwrap().code, ErrorCode::Timeout);
    }

    #[test]
    fn status_adds_other_clients_jobs() {
        let mut m = JobModel::default();
        let a = JobId::new();
        let changes = m.apply(HelperMsg::Status {
            jobs: vec![JobStatus {
                job_id: a,
                state: JobState::Probing,
                inputs: vec![WirePath(PathBuf::from("/menu/clip.mkv"))],
                percent: None,
            }],
        });
        assert_eq!(changes, vec![Change::Added(0)]);
        assert_eq!(m.jobs()[0].input, Path::new("/menu/clip.mkv"));
        assert_eq!(m.jobs()[0].target, None);
        assert_eq!(summary(&m.jobs()[0]), "Checking");
    }

    #[test]
    fn errors_pass_through() {
        let mut m = JobModel::default();
        assert_eq!(m.apply(HelperMsg::error("no")), vec![Change::Error("no".into())]);
        assert!(m.jobs().is_empty());
    }

    #[test]
    fn tagged_refusal_hands_the_request_back() {
        let mut m = JobModel::default();
        let folder = spec(&["/p/Photos"], "jpg");
        m.note_request("t9", vec![folder.clone()]);
        let refused = HelperMsg::Error {
            message: "too many".into(),
            tag: Some("t9".into()),
            reason: Some(Refusal::TooManyFiles),
        };
        assert_eq!(
            m.apply(refused.clone()),
            vec![Change::Refused {
                message: "too many".into(),
                reason: Some(Refusal::TooManyFiles),
                jobs: vec![folder]
            }]
        );
        assert_eq!(m.apply(refused), vec![Change::Error("too many".into())], "tag used up");
    }

    fn extract(input: &str, password: Option<&str>) -> JobSpec {
        let mut s = spec(&[input], "x");
        s.op = Op::Extract;
        s.target = None;
        s.options.insert("mode".into(), "smart".into());
        if let Some(p) = password {
            s.options.insert("password".into(), p.into());
        }
        s
    }

    fn password_failed(id: JobId) -> HelperMsg {
        HelperMsg::failed(id, ErrorCode::PasswordRequired, None)
    }

    #[test]
    fn password_retry_takes_over_the_row() {
        for broadcast_first in [false, true] {
            let mut m = JobModel::default();
            let a = JobId::new();
            m.note_request("t1", vec![extract("/s.zip", None), spec(&["/x/a.png"], "jpg")]);
            m.apply(accepted(&[a, JobId::new()], Some("t1"), &["/s.zip", "/x/a.png"]));
            assert_eq!(m.get(a).unwrap().spec, Some(extract("/s.zip", None)), "narrowed to its input");
            assert_eq!(m.apply(password_failed(a)), vec![Change::Updated(0), Change::NeedsPassword(0)]);
            // Other clients' extractions (no spec) aren't ours to ask about.
            let other = JobId::new();
            m.apply(accepted(&[other], None, &["/o.zip"]));
            assert!(!m.apply(password_failed(other)).contains(&Change::NeedsPassword(2)));

            // Retry with a password: the new job reuses row 0, whichever accepted comes first.
            m.note_retry("t2", extract("/s.zip", None), a);
            let b = JobId::new();
            let mut changes = Vec::new();
            if broadcast_first {
                changes.extend(m.apply(accepted(&[b], None, &["/s.zip"])));
                changes.extend(m.apply(progress(b, JobState::Running, Some(3.0))));
            }
            changes.extend(m.apply(accepted(&[b], Some("t2"), &["/s.zip"])));
            if broadcast_first {
                assert_eq!(
                    changes,
                    [Change::Added(3), Change::Updated(3), Change::Removed(3), Change::Updated(0)]
                );
            } else {
                assert_eq!(changes, [Change::Updated(0)]);
            }
            assert_eq!(m.jobs().len(), 3);
            assert!(m.get(a).is_none());
            let j = m.get(b).unwrap();
            assert_eq!((j.id, j.input.as_path()), (b, Path::new("/s.zip")));
            assert_eq!(j.state, if broadcast_first { JobState::Running } else { JobState::Queued });
            assert!(j.failure.is_none());
            assert_eq!(j.spec, Some(extract("/s.zip", None)));
            // Later events reach the row.
            assert_eq!(m.apply(progress(b, JobState::Running, Some(50.0))), [Change::Updated(0)]);
        }
    }

    #[test]
    fn passwords_are_never_kept() {
        let mut m = JobModel::default();
        let a = JobId::new();
        m.note_request("t", vec![extract("/s.zip", Some("hunter2"))]);
        m.apply(accepted(&[a], Some("t"), &["/s.zip"]));
        assert_eq!(m.get(a).unwrap().spec, Some(extract("/s.zip", None)));
    }

    #[test]
    fn folder_files_have_no_spec() {
        let mut m = JobModel::default();
        let a = JobId::new();
        let mut folder = spec(&["/p/Photos"], "jpg");
        folder.options.insert("contents".into(), "image".into());
        m.note_request("t", vec![folder]);
        m.apply(accepted(&[a], Some("t"), &["/p/Photos/x.png"]));
        let j = m.get(a).unwrap();
        assert_eq!((j.target.as_deref(), j.spec.as_ref()), (Some("jpg"), None));
    }

    #[test]
    fn cancel_retry_show_flags() {
        let mut m = JobModel::default();
        let (ours, other) = (JobId::new(), JobId::new());
        m.note_request("t", vec![spec(&["/x/a.png"], "jpg")]);
        m.apply(accepted(&[ours], Some("t"), &["/x/a.png"]));
        m.apply(accepted(&[other], None, &["/menu/b.png"]));
        let j = m.get(ours).unwrap();
        assert!(j.cancellable() && !j.retryable() && j.shown_output().is_none());
        m.apply(HelperMsg::failed(ours, ErrorCode::IoError, None));
        m.apply(HelperMsg::failed(other, ErrorCode::IoError, None));
        assert!(m.get(ours).unwrap().retryable() && !m.get(ours).unwrap().cancellable());
        assert!(!m.get(other).unwrap().retryable(), "not ours: spec unknown");
        assert!(m.retry(other, "t2").is_none());

        // Retry: same spec, and the new job takes over the row.
        assert_eq!(m.retry(ours, "t3"), Some(spec(&["/x/a.png"], "jpg")));
        let new = JobId::new();
        assert_eq!(m.apply(accepted(&[new], Some("t3"), &["/x/a.png"])), [Change::Updated(0)]);
        assert_eq!(m.jobs()[0].id, new);
        assert_eq!(m.jobs()[0].state, JobState::Queued);
        m.apply(HelperMsg::Done {
            job_id: new,
            output: WirePath(PathBuf::from("/x/a.jpg")),
            duration_ms: 1,
            in_bytes: 1,
            out_bytes: 1,
            method: "libvips".into(),
            gpu_failed: None,
        });
        assert_eq!(m.get(new).unwrap().shown_output(), Some(Path::new("/x/a.jpg")));
        assert!(!m.get(new).unwrap().retryable());
    }

    #[test]
    fn cancelled_extraction_says_n_of_m() {
        let mut m = JobModel::default();
        let a = JobId::new();
        m.apply(accepted(&[a], None, &["/x/big.zip"]));
        m.apply(HelperMsg::failed(
            a,
            ErrorCode::Cancelled,
            Some("cancelled during extraction: kept 3 of 10 files".to_string()),
        ));
        assert_eq!(summary(m.get(a).unwrap()), "Cancelled · kept 3 of 10 files");
        let b = JobId::new();
        m.apply(HelperMsg::failed(b, ErrorCode::Cancelled, None));
        assert_eq!(summary(m.get(b).unwrap()), ErrorCode::Cancelled.sentence());
    }

    #[test]
    fn clear_finished_keeps_active_and_kept_rows() {
        let mut m = JobModel::default();
        let ids: Vec<JobId> = (0..4).map(|_| JobId::new()).collect();
        m.apply(accepted(&ids, None, &["/a", "/b", "/c", "/d"]));
        m.apply(HelperMsg::failed(ids[0], ErrorCode::IoError, None));
        m.apply(progress(ids[1], JobState::Running, Some(5.0)));
        m.apply(HelperMsg::failed(ids[2], ErrorCode::PasswordRequired, None));
        assert!(m.clear_finished(&[ids[2]]));
        let left: Vec<JobId> = m.jobs().iter().map(|j| j.id).collect();
        assert_eq!(left, [ids[1], ids[2], ids[3]]);
        // The index follows the new positions.
        assert_eq!(m.apply(progress(ids[3], JobState::Running, None)), [Change::Updated(2)]);
        assert!(!m.clear_finished(&[ids[2]]), "nothing more to clear");
    }

    #[test]
    fn formatting() {
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1536), "1.5 KB");
        assert_eq!(bytes(5 * 1024 * 1024 * 1024), "5.0 GB");
        assert_eq!(duration(59), "59 s");
        assert_eq!(duration(3725), "1 h 2 min");
    }
}
