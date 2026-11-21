//! Helper core with real `khepri --worker` processes: pools, FIFO, retries, hangs, timeouts,
//! cancel + cleanup, disk reservations. Timing knobs are shrunk so every case takes seconds.

#[path = "../common/mod.rs"]
mod common;

use common::{fixtures, tree};
use khepri_core::protocol::{HelperMsg, JobId, JobSpec, JobState, Op};
use khepri_helper::{Config, Helper, Pool};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::broadcast::Receiver;

fn config(env: &[(&str, &str)]) -> Config {
    let mut c = Config::new(PathBuf::from(env!("CARGO_BIN_EXE_khepri")));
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
    assert!(matches!(first, HelperMsg::Accepted { ref job_ids } if job_ids == &ids));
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
    let mut cfg = config(&[("KHEPRI_WORKER_TEST", "slow"), ("KHEPRI_HEARTBEAT_MS", "200")]);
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
    let h = Helper::new(config(&[("KHEPRI_WORKER_TEST", &hook)]));
    let mut rx = h.subscribe();
    let ids = h.enqueue(vec![convert(&[&files[0]], "jpg")]);
    let done = finish(&mut rx, &ids, Duration::from_secs(30)).await;
    assert_eq!(code(&done[&ids[0]]), "done", "second attempt succeeds: {:?}", done[&ids[0]]);
    assert!(marker.exists());

    let h = Helper::new(config(&[("KHEPRI_WORKER_TEST", "panic")]));
    let mut rx = h.subscribe();
    let ids = h.enqueue(vec![convert(&[&files[0]], "jpg")]);
    let done = finish(&mut rx, &ids, Duration::from_secs(30)).await;
    let m = &done[&ids[0]];
    assert_eq!(code(m), "worker_crash");
    let HelperMsg::Failed { detail, message, .. } = m else { panic!() };
    assert!(detail.as_deref().unwrap().contains("attempt 2"), "{detail:?}");
    assert_eq!(message, "The converter stopped unexpectedly while working on this file.");
}

#[tokio::test(flavor = "multi_thread")]
async fn silent_worker_counts_as_crashed() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 1);
    let h = Helper::new(config(&[("KHEPRI_WORKER_TEST", "hang")]));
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
    let mut cfg = config(&[("KHEPRI_WORKER_TEST", "slow"), ("KHEPRI_HEARTBEAT_MS", "200")]);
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
    let mut cfg = config(&[("KHEPRI_WORKER_TEST", "slow"), ("KHEPRI_HEARTBEAT_MS", "200")]);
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
    cfg.fake_free_space = Some(khepri_core::space::MARGIN + 1_000_000); // room for one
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
async fn shortest_video_first_in_a_batch() {
    let tmp = tempfile::tempdir().unwrap();
    let big = tmp.path().join("big.mkv");
    let small = tmp.path().join("small.mkv");
    std::fs::copy(fixtures().join("video/clip.webm"), &big).unwrap(); // ~54 KB
    std::fs::copy(fixtures().join("video/clip.mkv"), &small).unwrap(); // ~39 KB
    let mut cfg = config(&[]);
    cfg.pool_sizes.insert(Pool::Remux, 1);
    let h = Helper::new(cfg);
    let mut rx = h.subscribe();
    let ids = h.enqueue(vec![convert(&[&big, &small], "mp4")]);
    let mut order = Vec::new();
    while order.len() < 2 {
        match rx.recv().await.unwrap() {
            HelperMsg::Done { output, .. } => {
                order.push(output.0.file_name().unwrap().to_string_lossy().into_owned())
            }
            m @ HelperMsg::Failed { .. } => panic!("{m:?}"),
            _ => {}
        }
    }
    assert_eq!(order, ["small.mp4", "big.mp4"], "ids {ids:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_a_deep_queue_reports_at_once_and_never_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let files = copies(tmp.path(), "images/photo.png", 6);
    let mut cfg = config(&[("KHEPRI_WORKER_TEST", "slow"), ("KHEPRI_HEARTBEAT_MS", "200")]);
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
    assert!(!tree(tmp.path()).iter().any(|p| p.ends_with(".jpg") || p.ends_with(".part")));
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
