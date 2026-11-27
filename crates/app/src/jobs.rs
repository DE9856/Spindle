//! The app's view of the helper's jobs, fed by helper events (no Slint, no I/O: unit-tested
//! on its own). `apply` returns which rows changed so the Slint model updates only those.

use khepri_core::ErrorCode;
use khepri_core::protocol::{HelperMsg, JobId, JobSpec, JobState, JobStatus};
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
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Added(usize),
    Updated(usize),
    /// The helper refused a request (bad enqueue, ...): show it, no row changes.
    Error(String),
}

#[derive(Default)]
pub struct JobModel {
    jobs: Vec<Job>,
    index: HashMap<JobId, usize>,
    /// Requests sent with a tag, until the tagged `accepted` reply names their jobs.
    requests: HashMap<String, Vec<JobSpec>>,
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
        self.requests.insert(tag.into(), jobs);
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
                let specs = tag.and_then(|t| self.requests.remove(&t));
                for (n, id) in job_ids.into_iter().enumerate() {
                    let i = self.entry(id, &mut changes);
                    let job = &mut self.jobs[i];
                    if job.input.as_os_str().is_empty()
                        && let Some(p) = inputs.get(n)
                    {
                        job.input = p.0.clone();
                    }
                    if job.target.is_none()
                        && let Some(specs) = &specs
                    {
                        job.target = target_for(specs, &job.input);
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
            }
            HelperMsg::PasswordNeeded { job_id, input } => {
                let i = self.entry(job_id, &mut changes);
                let job = &mut self.jobs[i];
                job.password_needed = true;
                if job.input.as_os_str().is_empty() {
                    job.input = input.0;
                }
            }
            HelperMsg::Status { jobs } => {
                for s in jobs {
                    self.apply_status(s, &mut changes);
                }
            }
            HelperMsg::Error { message } => changes.push(Change::Error(message)),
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
                detail: Some("lost the connection to the Khepri helper".into()),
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
        JobState::Failed | JobState::Cancelled => match &job.failure {
            Some(f) => f.message.clone(),
            None if job.state == JobState::Cancelled => ErrorCode::Cancelled.sentence().to_owned(),
            None => "Failed".into(),
        },
    }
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
    use khepri_core::protocol::{Op, WirePath};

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
        assert_eq!(m.apply(HelperMsg::Error { message: "no".into() }), vec![Change::Error("no".into())]);
        assert!(m.jobs().is_empty());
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
