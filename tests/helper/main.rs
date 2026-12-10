//! Helper core with real `spindle --worker` processes: pools, FIFO, retries, hangs, timeouts,
//! cancel + cleanup, disk reservations. Timing knobs are shrunk so every case takes seconds.

#[path = "../common/mod.rs"]
mod common;

use common::{fixtures, tree};
use spindle_core::ErrorCode;
use spindle_core::protocol::{ClientKind, HelperMsg, JobId, JobSpec, JobState, Op};
use spindle_helper::{Config, Helper, Pool};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::Receiver;

fn config(env: &[(&str, &str)]) -> Config {
    let mut c = Config::new(PathBuf::from(env!("CARGO_BIN_EXE_spindle")));
    c.worker_env = env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    c.silence = Duration::from_millis(1500);
    c.stop_grace = Duration::from_millis(300);
    c
}

fn convert(inputs: &[&Path], to: &str) -> JobSpec {
    JobSpec {
        op: Op::Convert,
        inputs: inputs.iter().map(|p| p.to_path_buf().into()).collect(),
        target: Some(to.into()),
        options: Default::default(),
        tool: None,
        params: None,
    }
}

fn copies(dir: &Path, fixture: &str, n: usize) -> Vec<PathBuf> {
    let ext = Path::new(fixture).extension().unwrap().to_str().unwrap();
    (0..n)
        .map(|i| {
            let p = dir.join(format!("f{i}.{ext}"));
            std::fs::copy(fixtures().join(fixture), &p).unwrap();
            p
        })
        .collect()
}

/// Collect events until every id has finished; returns final message per job.
async fn finish(rx: &mut Receiver<HelperMsg>, ids: &[JobId], limit: Duration) -> BTreeMap<JobId, HelperMsg> {
    let mut done = BTreeMap::new();
    let deadline = Instant::now() + limit;
    while done.len() < ids.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        let msg = tokio::time::timeout(left, rx.recv()).await.expect("jobs finish in time").unwrap();
        match &msg {
            HelperMsg::Done { job_id, .. } | HelperMsg::Failed { job_id, .. } if ids.contains(job_id) => {
                done.insert(*job_id, msg.clone());
            }
            _ => {}
        }
    }
    done
}

fn code(m: &HelperMsg) -> &str {
    match m {
        HelperMsg::Failed { code, .. } => code.as_str(),
        HelperMsg::Done { .. } => "done",
        _ => "?",
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn batch_runs_every_file_as_its_own_job() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 5);
    let h = Helper::new(config(&[]));
    let mut rx = h.subscribe();
    let refs: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let ids = h.enqueue(vec![convert(&refs, "webp")]);
    assert_eq!(ids.len(), 5, "one job per input");
    let first = rx.recv().await.unwrap();
    assert!(matches!(first, HelperMsg::Accepted { ref job_ids, .. } if job_ids == &ids));
    let done = finish(&mut rx, &ids, Duration::from_secs(30)).await;
    assert!(done.values().all(|m| code(m) == "done"), "{done:?}");
    assert_eq!(tree(tmp.path()).iter().filter(|p| p.ends_with(".webp")).count(), 5);
    assert_eq!(h.active(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn pool_size_limits_parallel_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 4);
    // Heartbeat must beat the shrunk 1.5 s silence limit during the 2 s pause.
    let mut cfg = config(&[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    cfg.pool_sizes.insert(Pool::PerCore, 2);
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let refs: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let ids = h.enqueue(vec![convert(&refs, "jpg")]);
    tokio::time::sleep(Duration::from_millis(700)).await;
    let st = h.status();
    let running = st.iter().filter(|s| s.state == JobState::Running).count();
    let queued = st.iter().filter(|s| s.state == JobState::Queued).count();
    assert_eq!((running, queued), (2, 2), "{st:?}");
    // FIFO: the first two ids are the running ones.
    let running_ids: Vec<JobId> =
        st.iter().filter(|s| s.state == JobState::Running).map(|s| s.job_id).collect();
    assert!(running_ids.contains(&ids[0]) && running_ids.contains(&ids[1]));
    let done = finish(&mut rx, &ids, Duration::from_secs(30)).await;
    assert!(done.values().all(|m| code(m) == "done"), "{done:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_is_retried_once() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 1);
    let marker = tmp.path().join("crashed-once");
    let hook = format!("panic-once:{}", marker.display());
    let h = Helper::new(config(&[("SPINDLE_WORKER_TEST", &hook)]));
    let mut rx = h.subscribe();
    let ids = h.enqueue(vec![convert(&[&files[0]], "jpg")]);
    let done = finish(&mut rx, &ids, Duration::from_secs(30)).await;
    assert_eq!(code(&done[&ids[0]]), "done", "second attempt succeeds: {:?}", done[&ids[0]]);
    assert!(marker.exists());

    let h = Helper::new(config(&[("SPINDLE_WORKER_TEST", "panic")]));
    let mut rx = h.subscribe();
    let ids = h.enqueue(vec![convert(&[&files[0]], "jpg")]);
    let done = finish(&mut rx, &ids, Duration::from_secs(30)).await;
    let m = &done[&ids[0]];
    assert_eq!(code(m), "worker_crash");
    let HelperMsg::Failed { detail, message, .. } = m else { panic!() };
    assert!(detail.as_deref().unwrap().contains("attempt 2"), "{detail:?}");
    assert_eq!(message, "The converter stopped unexpectedly while working on this file.");
}

/// Each job gets its own scratch folder as `TMPDIR`, emptied before a retry and deleted at
/// the end; the job carries its sandbox spec (checked by the worker's `scratch-once` hook).
#[tokio::test(flavor = "multi_thread")]
async fn scratch_per_job_is_emptied_for_retries_and_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 1);
    let marker = tmp.path().join("crashed-once");
    let hook = format!("scratch-once:{}", marker.display());
    let mut cfg = config(&[("SPINDLE_WORKER_TEST", &hook)]);
    let base = tmp.path().join("scratch");
    cfg.scratch_dir = Some(base.clone());
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let ids = h.enqueue(vec![convert(&[&files[0]], "jpg")]);
    let done = finish(&mut rx, &ids, Duration::from_secs(30)).await;
    assert_eq!(code(&done[&ids[0]]), "done", "retry saw a clean scratch: {:?}", done[&ids[0]]);
    assert!(marker.exists(), "the first attempt ran");
    // Deleted off the async threads: give it a moment.
    let left = || std::fs::read_dir(&base).expect("scratch base exists").count();
    let deadline = Instant::now() + Duration::from_secs(5);
    while left() > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(left(), 0, "scratch removed after the job");
}

#[tokio::test(flavor = "multi_thread")]
async fn silent_worker_counts_as_crashed() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 1);
    let h = Helper::new(config(&[("SPINDLE_WORKER_TEST", "hang")]));
    let mut rx = h.subscribe();
    let start = Instant::now();
    let ids = h.enqueue(vec![convert(&[&files[0]], "jpg")]);
    let done = finish(&mut rx, &ids, Duration::from_secs(20)).await;
    assert_eq!(code(&done[&ids[0]]), "worker_crash");
    let t = start.elapsed();
    assert!(t >= Duration::from_secs(3) && t < Duration::from_secs(8), "two silent attempts of 1.5 s: {t:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_is_final_and_cleans_up() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 1);
    let mut cfg = config(&[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    cfg.other_timeout = Duration::from_millis(800);
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let ids = h.enqueue(vec![convert(&[&files[0]], "jpg")]);
    let done = finish(&mut rx, &ids, Duration::from_secs(20)).await;
    assert_eq!(code(&done[&ids[0]]), "timeout");
    assert_eq!(tree(tmp.path()), ["f0.png"], "announced .part deleted");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_running_and_queued_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 3);
    let mut cfg = config(&[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    cfg.pool_sizes.insert(Pool::PerCore, 1);
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let refs: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let ids = h.enqueue(vec![convert(&refs, "jpg")]);
    // Wait until the first job is in its slow phase (its .part exists).
    let deadline = Instant::now() + Duration::from_secs(10);
    while !tree(tmp.path()).iter().any(|p| p.ends_with(".part")) {
        assert!(Instant::now() < deadline, "first job never started");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let start = Instant::now();
    assert_eq!(h.cancel(Some(ids[0]), false), 1);
    assert_eq!(h.cancel(Some(ids[2]), false), 1, "queued job");
    let done = finish(&mut rx, &[ids[0], ids[2]], Duration::from_secs(10)).await;
    assert_eq!(code(&done[&ids[0]]), "cancelled");
    assert_eq!(code(&done[&ids[2]]), "cancelled");
    assert!(start.elapsed() < Duration::from_secs(2), "cancel is quick: {:?}", start.elapsed());
    // The middle job still runs to completion.
    let rest = finish(&mut rx, &[ids[1]], Duration::from_secs(20)).await;
    assert_eq!(code(&rest[&ids[1]]), "done");
    let left = tree(tmp.path());
    assert!(!left.iter().any(|p| p.ends_with(".part")), "{left:?}");
    assert_eq!(left.iter().filter(|p| p.ends_with(".jpg")).count(), 1, "{left:?}");

    assert_eq!(h.cancel(None, true), 0, "nothing left to cancel");
}

#[tokio::test(flavor = "multi_thread")]
async fn disk_reservations_add_up_across_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 3); // ~210 KB each, estimate 3x
    let mut cfg = config(&[]);
    cfg.fake_free_space = Some(spindle_core::space::MARGIN + 1_000_000); // room for one
    cfg.pool_sizes.insert(Pool::PerCore, 3);
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let refs: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let ids = h.enqueue(vec![convert(&refs, "webp")]);
    let done = finish(&mut rx, &ids, Duration::from_secs(30)).await;
    let codes: Vec<&str> = ids.iter().map(|i| code(&done[i])).collect();
    assert!(codes.contains(&"done") && codes.contains(&"out_of_space"), "{codes:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn probe_moves_video_jobs_to_the_right_pool() {
    let tmp = tempfile::tempdir().unwrap();
    let enc = copies(tmp.path(), "video/clip.webm", 2); // VP9: MOV needs a re-encode
    let remux = tmp.path().join("r.mkv");
    std::fs::copy(fixtures().join("video/clip.mkv"), &remux).unwrap(); // H.264: MOV takes it
    let mut cfg = config(&[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    cfg.pool_sizes.insert(Pool::VideoCpu, 1);
    cfg.pool_sizes.insert(Pool::Remux, 1);
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let ids = h.enqueue(vec![convert(&[&enc[0], &enc[1], &remux], "mov")]);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let st = h.status();
        let running: Vec<JobId> =
            st.iter().filter(|s| s.state == JobState::Running).map(|s| s.job_id).collect();
        if running.len() == 2 {
            assert!(running.contains(&ids[2]), "the remux runs beside an encode: {st:?}");
            break;
        }
        assert!(Instant::now() < deadline, "never 2 running: {st:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut methods = BTreeMap::new();
    let deadline = Instant::now() + Duration::from_secs(40);
    while methods.len() < 3 {
        let left = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(left, rx.recv()).await.expect("jobs finish").unwrap() {
            HelperMsg::Done { job_id, method, .. } => {
                methods.insert(job_id, method);
            }
            m @ HelperMsg::Failed { .. } => panic!("{m:?}"),
            _ => {}
        }
    }
    assert!(methods[&ids[0]].contains("libopenh264"), "{methods:?}");
    assert!(methods[&ids[1]].contains("libopenh264"), "{methods:?}");
    assert_eq!(methods[&ids[2]], "remux");
}

/// Shortest video first by the probed length, not file size: `short.ts` is half of
/// `clip.ts` padded with MPEG-TS null packets, so it is bigger but plays ~1 s, not 2 s.
#[tokio::test(flavor = "multi_thread")]
async fn shortest_video_by_duration_runs_first() {
    let tmp = tempfile::tempdir().unwrap();
    let full = std::fs::read(fixtures().join("video/clip.ts")).unwrap();
    let mut short = full[..(full.len() / 2 / 188) * 188].to_vec();
    let mut null = vec![0xFFu8; 188];
    null[..4].copy_from_slice(&[0x47, 0x1F, 0xFF, 0x10]);
    while short.len() <= full.len() + 188 * 20 {
        short.extend_from_slice(&null);
    }
    let (short_p, long_p, block) =
        (tmp.path().join("short.ts"), tmp.path().join("long.ts"), tmp.path().join("b.mkv"));
    std::fs::write(&short_p, &short).unwrap();
    std::fs::write(&long_p, &full).unwrap();
    std::fs::copy(fixtures().join("video/clip.mkv"), &block).unwrap();
    assert!(short.len() > full.len());
    let mut cfg = config(&[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    cfg.pool_sizes.insert(Pool::Remux, 1);
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    // A first request holds the only remux slot while the second one's probes finish.
    let first = h.enqueue(vec![convert(&[&block], "mp4")]);
    let deadline = Instant::now() + Duration::from_secs(15);
    while !h.status().iter().any(|s| s.job_id == first[0] && s.state == JobState::Running) {
        assert!(Instant::now() < deadline, "blocker never ran");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ids = h.enqueue(vec![convert(&[&long_p, &short_p], "mp4")]);
    let mut order = Vec::new();
    while order.len() < 3 {
        match rx.recv().await.unwrap() {
            HelperMsg::Done { output, .. } => {
                order.push(output.0.file_name().unwrap().to_string_lossy().into_owned())
            }
            m @ HelperMsg::Failed { .. } => panic!("{m:?}"),
            _ => {}
        }
    }
    assert_eq!(order, ["b.mp4", "short.mp4", "long.mp4"], "ids {ids:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_deep_queue_reports_at_once_and_never_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 6);
    let mut cfg = config(&[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    cfg.pool_sizes.insert(Pool::PerCore, 1);
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let refs: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let ids = h.enqueue(vec![convert(&refs, "jpg")]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let start = Instant::now();
    assert_eq!(h.cancel(Some(ids[5]), false), 1);
    let done = finish(&mut rx, &[ids[5]], Duration::from_secs(1)).await;
    assert_eq!(code(&done[&ids[5]]), "cancelled");
    assert!(start.elapsed() < Duration::from_millis(500), "no wait behind slow jobs");
    assert_eq!(h.cancel(None, true), 5, "the rest");
    let rest = finish(&mut rx, &ids[..5], Duration::from_secs(10)).await;
    assert!(rest.values().all(|m| code(m) == "cancelled"), "{rest:?}");
    let left = tree(tmp.path());
    assert!(!left.iter().any(|p| p.ends_with(".jpg") || p.ends_with(".part")), "{left:?}");
    // No duplicate final events for any job.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut extra = 0;
    while let Ok(m) = rx.try_recv() {
        if matches!(m, HelperMsg::Done { .. } | HelperMsg::Failed { .. }) {
            extra += 1;
        }
    }
    assert_eq!(extra, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_extraction_keeps_finished_files() {
    use spindle_core::protocol::Op;
    let tmp = tempfile::tempdir().unwrap();
    // A ZIP of 40 x 2 MB files (its index gives the total for "N of M"); the slow hook pauses
    // on the first progress, then extraction runs.
    let src = tmp.path().join("src/data");
    std::fs::create_dir_all(&src).unwrap();
    for i in 0..40 {
        let bytes: Vec<u8> =
            (0..2_000_000u32).map(|x| (x.wrapping_mul(2_654_435_761) >> 13) as u8 ^ i as u8).collect();
        std::fs::write(src.join(format!("f{i:02}.bin")), bytes).unwrap();
    }
    let archive = tmp.path().join("big.zip");
    // Build it with the CLI through an isolated helper (never the user's real one).
    let r = common::spindle(
        tmp.path(),
        &[OsStr::new("compress"), OsStr::new("--to"), OsStr::new("zip"), src.as_os_str()],
    );
    assert!(matches!(r, common::Outcome::Done { .. }), "{r:?}");
    std::fs::rename(tmp.path().join("src/data.zip"), &archive).unwrap();
    let out = tmp.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let h = Helper::new(config(&[("SPINDLE_HEARTBEAT_MS", "200")]));
    let mut rx = h.subscribe();
    let mut options = serde_json::Map::new();
    options.insert("into".into(), out.to_string_lossy().into_owned().into());
    let spec = JobSpec {
        op: Op::Extract,
        inputs: vec![archive.clone().into()],
        target: None,
        options,
        tool: None,
        params: None,
    };
    let ids = h.enqueue(vec![spec]);
    // Cancel once a few files exist in the staging folder.
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let n = tree(&out).iter().filter(|p| p.ends_with(".bin")).count();
        if n >= 3 {
            break;
        }
        assert!(Instant::now() < deadline, "extraction never progressed");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    h.cancel(Some(ids[0]), false);
    let done = finish(&mut rx, &ids, Duration::from_secs(10)).await;
    let HelperMsg::Failed { code, detail, .. } = &done[&ids[0]] else { panic!("{:?}", done[&ids[0]]) };
    assert_eq!(code.as_str(), "cancelled");
    let detail = detail.as_deref().unwrap();
    assert!(detail.starts_with("kept "), "{detail}");
    let kept = tree(&out);
    let files: Vec<_> = kept.iter().filter(|p| p.ends_with(".bin")).collect();
    assert!(!files.is_empty() && files.len() < 40, "{kept:?}");
    // Engine -> worker -> helper all keep "N of M" (the Queue and History show it).
    assert!(detail.starts_with(&format!("kept {} of 40 files in ", files.len())), "{detail}");
    assert!(!kept.iter().any(|p| p.contains(".part")), "no staging left: {kept:?}");
    for f in files {
        assert_eq!(std::fs::metadata(out.join(f)).unwrap().len(), 2_000_000, "{f} complete");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn history_records_jobs_and_recovers_after_a_crash() {
    use spindle_helper::history::History;
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("state/history.db");
    let files = copies(tmp.path(), "images/photo.png", 2);
    let mut cfg = config(&[]);
    cfg.history = Some(db.clone());
    let h = Helper::new(cfg.clone());
    let mut rx = h.subscribe();
    let ids = h.enqueue(vec![convert(&[&files[0]], "jpg"), convert(&[&files[1]], "mp4")]);
    finish(&mut rx, &ids, Duration::from_secs(30)).await;
    drop(h);
    let rows = History::open(&db).unwrap().recent(10);
    let state = |id: JobId| rows.iter().find(|r| r.id == id.to_string()).map(|r| r.state.clone());
    assert_eq!(state(ids[0]).as_deref(), Some("done"));
    assert_eq!(state(ids[1]).as_deref(), Some("failed"));

    // Simulate a helper that died mid-job: a running row with an announced leftover.
    let hist = History::open(&db).unwrap();
    let ghost = JobId::new();
    hist.queued(ghost, &convert(&[&files[0]], "webp"));
    hist.running(ghost);
    let leftover = tmp.path().join("f0.webp.part");
    std::fs::write(&leftover, b"half").unwrap();
    hist.partial(ghost, &leftover);
    drop(hist);
    let _h2 = Helper::new(cfg); // startup recovery
    assert!(!leftover.exists(), "leftover deleted at startup");
    let rows = History::open(&db).unwrap().recent(10);
    let g = rows.iter().find(|r| r.id == ghost.to_string()).unwrap();
    assert_eq!((g.state.as_str(), g.code.as_deref()), ("failed", Some("worker_crash")));
}

fn notices(log: &Path) -> Vec<spindle_core::notice::Notice> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn notifying(dir: &Path, env: &[(&str, &str)]) -> (Helper, PathBuf) {
    let log = dir.join("notifications.jsonl");
    let mut cfg = config(env);
    cfg.notify = spindle_helper::Notify::Log(log.clone());
    (Helper::new(cfg), log)
}

#[tokio::test(flavor = "multi_thread")]
async fn menu_batch_notifies_once_plus_once_per_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let mut files = copies(tmp.path(), "images/photo.png", 2);
    let bad = tmp.path().join("bad.png");
    std::fs::write(&bad, b"not a png at all").unwrap();
    files.insert(1, bad);
    let (h, log) = notifying(tmp.path(), &[]);
    let mut rx = h.subscribe();
    let refs: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let ids = h.enqueue_for(vec![convert(&refs, "webp")], ClientKind::Menu);
    let done = finish(&mut rx, &ids, Duration::from_secs(30)).await;
    assert_eq!(code(&done[&ids[1]]), "unsupported_format", "{done:?}");
    let n = notices(&log);
    assert_eq!(n.len(), 2, "{n:?}");
    let fail = n.iter().find(|n| n.error).unwrap();
    assert_eq!(fail.summary, "Couldn't convert bad.png");
    assert_eq!(fail.body, ErrorCode::UnsupportedFormat.sentence());
    let ok = n.iter().find(|n| !n.error).unwrap();
    assert_eq!(ok.summary, "2 of 3 files converted");
    assert_eq!(ok.reveal.len(), 2);
    assert!(ok.reveal.iter().all(|p| p.0.extension() == Some(OsStr::new("webp"))));

    // The same batch from the CLI: silent.
    let ids = h.enqueue(vec![convert(&refs, "jpg")]);
    finish(&mut rx, &ids, Duration::from_secs(30)).await;
    assert_eq!(notices(&log).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_failures_are_capped_and_cancelled_jobs_are_silent() {
    let tmp = tempfile::tempdir().unwrap();
    let bad: Vec<PathBuf> = (0..7)
        .map(|i| {
            let p = tmp.path().join(format!("bad{i}.png"));
            std::fs::write(&p, b"garbage").unwrap();
            p
        })
        .collect();
    let (h, log) = notifying(tmp.path(), &[]);
    let mut rx = h.subscribe();
    let refs: Vec<&Path> = bad.iter().map(PathBuf::as_path).collect();
    let ids = h.enqueue_for(vec![convert(&refs, "jpg")], ClientKind::App);
    finish(&mut rx, &ids, Duration::from_secs(30)).await;
    let n = notices(&log);
    assert_eq!(n.len(), 6, "5 per-file + 1 summary: {n:?}");
    assert!(n.iter().all(|n| n.error));
    assert_eq!(n[5].summary, "2 more files couldn't be converted");

    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 3);
    let (h, log) = notifying(tmp.path(), &[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    let mut rx = h.subscribe();
    let refs: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
    let ids = h.enqueue_for(vec![convert(&refs, "jpg")], ClientKind::Menu);
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.cancel(None, true);
    finish(&mut rx, &ids, Duration::from_secs(30)).await;
    assert!(notices(&log).is_empty(), "{:?}", notices(&log));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_folder_job_leaves_no_empty_output_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("Shots");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    copies(&dir, "images/photo.png", 2);
    copies(&dir.join("sub"), "images/photo.png", 1);
    let mut cfg = config(&[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    cfg.recursive_folders = true; // the setting applies when the job doesn't say
    let log = tmp.path().join("n.jsonl");
    cfg.notify = spindle_helper::Notify::Log(log.clone());
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let mut job = convert(&[&dir], "jpg");
    job.options.insert("contents".into(), "image".into());
    let s = h.submit(vec![job], ClientKind::Menu).unwrap();
    assert_eq!(s.ids.len(), 3, "recursive by setting");
    assert!(s.inputs.iter().any(|p| p.0 == dir.join("sub/f0.png")));
    let out = tmp.path().join("Shots (JPG)");
    assert!(out.is_dir());
    assert_eq!(h.cancel(None, true), 3);
    let done = finish(&mut rx, &s.ids, Duration::from_secs(10)).await;
    assert!(done.values().all(|m| code(m) == "cancelled"));
    assert!(!out.exists(), "empty output folders are removed: {:?}", tree(tmp.path()));
    assert!(!log.exists(), "cancelled jobs don't notify");
}

/// Explorer runs one `spindle enqueue` per selected file: the helper merges them back.
#[tokio::test(flavor = "multi_thread")]
async fn menu_requests_per_file_become_one_batch_and_one_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 3);
    let log = tmp.path().join("n.jsonl");
    let mut cfg = config(&[]);
    cfg.notify = spindle_helper::Notify::Log(log.clone());
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let mut ids = Vec::new();
    for f in &files {
        ids.extend(h.enqueue_for(vec![convert(&[f], "webp")], ClientKind::Menu));
    }
    finish(&mut rx, &ids, Duration::from_secs(20)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let n = std::fs::read_to_string(&log).unwrap();
    assert_eq!(n.lines().count(), 1, "one notification for the three clicks: {n}");
    assert!(n.contains("3 files converted"), "{n}");

    // Compress: three requests, one archive with all three files.
    let compress =
        |f: &Path| JobSpec { op: Op::Compress, target: Some("zip".into()), ..convert(&[f], "zip") };
    let mut zip_ids = Vec::new();
    for f in &files {
        zip_ids.extend(h.enqueue_for(vec![compress(f)], ClientKind::Menu));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(zip_ids.iter().all(|id| *id == zip_ids[0]), "same job: {zip_ids:?}");
    let done = finish(&mut rx, &zip_ids[..1], Duration::from_secs(20)).await;
    let HelperMsg::Done { output, .. } = &done[&zip_ids[0]] else { panic!("{:?}", done) };
    assert_eq!(
        output.0.file_name(),
        Some(OsStr::new(&format!("{}.zip", tmp.path().file_name().unwrap().to_string_lossy())))
    );
    // Extract it to check its contents.
    let x = tmp.path().join("x");
    std::fs::create_dir(&x).unwrap();
    let ex = h.enqueue(vec![JobSpec {
        op: Op::Extract,
        options: serde_json::json!({"into": x, "mode": "folder"}).as_object().unwrap().clone(),
        ..convert(&[&output.0], "zip")
    }]);
    finish(&mut rx, &ex, Duration::from_secs(20)).await;
    let inside = tree(&x);
    assert_eq!(inside.iter().filter(|p| p.ends_with(".png")).count(), 3, "{inside:?}");
}
