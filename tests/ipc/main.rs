//! Helper over its socket: on-demand start, single instance, stale socket, many clients,
//! subscribe/enqueue/status/cancel/targets, bad input, idle exit.

#[path = "../common/mod.rs"]
mod common;

use common::fixtures;
use spindle_core::protocol::{ClientKind, ClientMsg, HelperMsg, JobId, JobSpec, Op};
use spindle_helper::client::Client;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_spindle");

/// A helper process for one test, killed on drop.
struct HelperProc {
    child: Child,
}

impl Drop for HelperProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Helpers in tests never touch the user's real history: state goes next to the socket
/// (callers may override `SPINDLE_STATE_DIR`).
fn start_helper(sock: &Path, env: &[(&str, &str)]) -> HelperProc {
    let child = Command::new(BIN)
        .args(["--helper", "--socket"])
        .arg(sock)
        .env("SPINDLE_STATE_DIR", sock.with_extension("state"))
        .envs(env.iter().copied())
        .spawn()
        .unwrap();
    HelperProc { child }
}

async fn connect(sock: &Path) -> Client {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Client::connect(sock, ClientKind::Cli).await {
            Ok(c) => return c,
            Err(_) if Instant::now() < deadline => tokio::time::sleep(Duration::from_millis(10)).await,
            Err(e) => panic!("connect: {e}"),
        }
    }
}

async fn recv(c: &mut Client) -> HelperMsg {
    tokio::time::timeout(Duration::from_secs(20), c.recv())
        .await
        .expect("reply in time")
        .unwrap()
        .expect("open")
}

fn convert(input: &Path, to: &str) -> JobSpec {
    JobSpec {
        op: Op::Convert,
        inputs: vec![input.to_path_buf().into()],
        target: Some(to.into()),
        options: Default::default(),
        tool: None,
        params: None,
    }
}

fn png_in(dir: &Path) -> PathBuf {
    let p = dir.join("photo.png");
    std::fs::copy(fixtures().join("images/photo.png"), &p).unwrap();
    p
}

/// Wait for a final event of `id` on a subscribed client.
async fn final_of(c: &mut Client, id: JobId) -> HelperMsg {
    loop {
        let m = recv(c).await;
        match &m {
            HelperMsg::Done { job_id, .. } | HelperMsg::Failed { job_id, .. } if *job_id == id => return m,
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn started_on_demand_and_exits_when_idle() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("spindle.sock");
    let start = Instant::now();
    let mut c = Client::connect_or_start_with(&sock, Path::new(BIN), ClientKind::Menu, |cmd| {
        cmd.env("SPINDLE_IDLE_MS", "400").env("SPINDLE_STATE_DIR", sock.with_extension("state"));
    })
    .await
    .unwrap();
    let cold = start.elapsed();
    c.send(&ClientMsg::Status).await.unwrap();
    assert!(matches!(recv(&mut c).await, HelperMsg::Status { ref jobs } if jobs.is_empty()));
    println!("cold start to first reply: {:?}", start.elapsed());
    assert!(cold < Duration::from_secs(2), "{cold:?}");
    // A second client finds it running.
    let warm = Instant::now();
    let _c2 = Client::connect_or_start(&sock, Path::new(BIN), ClientKind::Cli).await.unwrap();
    println!("warm connect: {:?}", warm.elapsed());
    assert!(warm.elapsed() < Duration::from_millis(200));
    drop(c);
    drop(_c2);
    let deadline = Instant::now() + Duration::from_secs(5);
    while sock.exists() {
        assert!(Instant::now() < deadline, "helper did not exit when idle");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_helper_per_socket_and_stale_sockets_are_reclaimed() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("k.sock");
    let mut a = start_helper(&sock, &[]);
    let _ = connect(&sock).await;
    let b = Command::new(BIN)
        .args(["--helper", "--socket"])
        .arg(&sock)
        .env("SPINDLE_STATE_DIR", tmp.path().join("state-b"))
        .status()
        .unwrap();
    assert!(b.success(), "second helper exits cleanly");
    assert!(a.child.try_wait().unwrap().is_none(), "first keeps running");
    // Crash the first: its socket file stays behind (Unix; a Windows pipe goes with its server).
    a.child.kill().unwrap();
    a.child.wait().unwrap();
    #[cfg(unix)]
    assert!(sock.exists(), "stale socket left by a crash");
    let _c = start_helper(&sock, &[]);
    let mut client = connect(&sock).await;
    client.send(&ClientMsg::Status).await.unwrap();
    assert!(matches!(recv(&mut client).await, HelperMsg::Status { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn subscribers_see_jobs_from_other_clients() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("k.sock");
    let _h = start_helper(&sock, &[]);
    let mut app = connect(&sock).await;
    app.send(&ClientMsg::Subscribe).await.unwrap();
    let mut menu = connect(&sock).await;
    let png = png_in(tmp.path());
    menu.send(&ClientMsg::Enqueue { jobs: vec![convert(&png, "jpg")], tag: None }).await.unwrap();
    let HelperMsg::Accepted { job_ids, .. } = recv(&mut menu).await else { panic!("accepted") };
    assert_eq!(job_ids.len(), 1);
    let done = final_of(&mut app, job_ids[0]).await;
    let HelperMsg::Done { output, .. } = done else { panic!("{done:?}") };
    assert!(output.0.ends_with("photo.jpg") && output.0.is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn status_and_cancel_over_the_socket() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("k.sock");
    let _h = start_helper(&sock, &[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    let mut c = connect(&sock).await;
    c.send(&ClientMsg::Subscribe).await.unwrap();
    let png = png_in(tmp.path());
    c.send(&ClientMsg::Enqueue { jobs: vec![convert(&png, "jpg")], tag: None }).await.unwrap();
    let id = loop {
        if let HelperMsg::Accepted { job_ids, .. } = recv(&mut c).await {
            break job_ids[0];
        }
    };
    tokio::time::sleep(Duration::from_millis(400)).await;
    let mut other = connect(&sock).await;
    other.send(&ClientMsg::Status).await.unwrap();
    let HelperMsg::Status { jobs } = recv(&mut other).await else { panic!() };
    assert_eq!(jobs.len(), 1);
    other.send(&ClientMsg::Cancel { job_id: Some(id), all: false }).await.unwrap();
    assert!(matches!(recv(&mut other).await, HelperMsg::Cancelled { count: 1 }));
    let f = final_of(&mut c, id).await;
    assert!(matches!(f, HelperMsg::Failed { ref code, .. } if code.as_str() == "cancelled"), "{f:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn targets_and_bad_input() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("k.sock");
    let _h = start_helper(&sock, &[]);
    let mut c = connect(&sock).await;
    c.send(&ClientMsg::Targets { mime: Some("audio/x-wav".into()), path: None }).await.unwrap();
    let HelperMsg::Targets { targets } = recv(&mut c).await else { panic!() };
    assert!(targets.iter().any(|t| t.ext() == "mp3"));
    c.send_raw("{this is not json").await.unwrap();
    assert!(matches!(recv(&mut c).await, HelperMsg::Error { .. }));
    c.send(&ClientMsg::Status).await.unwrap();
    assert!(matches!(recv(&mut c).await, HelperMsg::Status { .. }), "connection survives garbage");

    let mut raw = Client::connect_raw(&sock).await.unwrap();
    raw.send(&ClientMsg::Status).await.unwrap();
    let HelperMsg::Error { message, .. } = recv(&mut raw).await else { panic!() };
    assert!(message.contains("hello"), "{message}");
    assert!(raw.recv().await.unwrap().is_none(), "closed after a missing hello");

    let mut old = Client::connect_raw(&sock).await.unwrap();
    old.send_raw(r#"{"type":"hello","proto":99,"client":"cli"}"#).await.unwrap();
    let HelperMsg::Error { message, .. } = recv(&mut old).await else { panic!() };
    assert!(message.contains("99"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn history_command_shows_helper_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("k.sock");
    let state = tmp.path().join("state");
    let state_s = state.to_str().unwrap().to_owned();
    let _h = start_helper(&sock, &[("SPINDLE_STATE_DIR", &state_s)]);
    let mut c = connect(&sock).await;
    c.send(&ClientMsg::Subscribe).await.unwrap();
    let png = png_in(tmp.path());
    c.send(&ClientMsg::Enqueue { jobs: vec![convert(&png, "webp"), convert(&png, "mp3")], tag: None })
        .await
        .unwrap();
    let ids = loop {
        if let HelperMsg::Accepted { job_ids, .. } = recv(&mut c).await {
            break job_ids;
        }
    };
    // Jobs finish in any order: collect both.
    let mut left: Vec<JobId> = ids.clone();
    while !left.is_empty() {
        if let HelperMsg::Done { job_id, .. } | HelperMsg::Failed { job_id, .. } = recv(&mut c).await {
            left.retain(|i| *i != job_id);
        }
    }
    let run = |json: bool| {
        let mut cmd = Command::new(BIN);
        cmd.env("SPINDLE_STATE_DIR", &state_s);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.arg("history").output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let text = run(false);
    assert!(text.contains("done") && text.contains("photo.webp"), "{text}");
    assert!(text.contains("This file type can't be converted to that format."), "{text}");
    let rows: Vec<serde_json::Value> = run(true).lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().any(|r| r["state"] == "done" && r["output"].as_str().unwrap().ends_with("photo.webp"))
    );

    let empty = tmp.path().join("nothing");
    let out = Command::new(BIN).env("SPINDLE_STATE_DIR", &empty).arg("history").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "No history yet.");
}

// Unix only: on Windows any path maps to a valid pipe name (`platform::ipc_name`).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_that_cannot_start_is_reported_at_once() {
    // Longer than a Unix socket path may be (108 bytes): the helper exits with an error.
    let tmp = tempfile::tempdir().unwrap();
    let long = tmp.path().join("x".repeat(120)).join("k.sock");
    let start = Instant::now();
    let r = Client::connect_or_start_with(&long, Path::new(BIN), ClientKind::Cli, |cmd| {
        cmd.env("SPINDLE_STATE_DIR", tmp.path().join("state"));
    })
    .await;
    assert!(r.is_err());
    assert!(start.elapsed() < Duration::from_secs(1), "no 5 s wait: {:?}", start.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn menu_jobs_notify_cli_jobs_do_not() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("k.sock");
    let _h = start_helper(&sock, &[]);
    let log = sock.with_extension("state").join("notifications.jsonl");
    let input = png_in(tmp.path());

    let mut cli = connect(&sock).await;
    cli.send(&ClientMsg::Subscribe).await.unwrap();
    cli.send(&ClientMsg::Enqueue { jobs: vec![convert(&input, "jpg")], tag: None }).await.unwrap();
    let HelperMsg::Accepted { job_ids, .. } = recv(&mut cli).await else { panic!() };
    assert!(matches!(final_of(&mut cli, job_ids[0]).await, HelperMsg::Done { .. }));
    assert!(!log.exists(), "CLI jobs are silent");

    let mut menu = Client::connect(&sock, ClientKind::Menu).await.unwrap();
    menu.send(&ClientMsg::Enqueue { jobs: vec![convert(&input, "webp")], tag: None }).await.unwrap();
    let id = loop {
        if let HelperMsg::Accepted { job_ids, .. } = recv(&mut cli).await {
            break job_ids[0];
        }
    };
    assert!(matches!(final_of(&mut cli, id).await, HelperMsg::Done { .. }));
    let lines = std::fs::read_to_string(&log).unwrap();
    let n: Vec<spindle_core::notice::Notice> =
        lines.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0].summary, "Converted photo.webp");
    assert_eq!(
        n[0].body,
        format!("Saved photo.webp in {}", tmp.path().file_name().unwrap().to_string_lossy())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn abusive_clients_do_not_hurt_the_helper() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("k.sock");
    let _h = start_helper(&sock, &[]);
    let mut c = connect(&sock).await;

    // Not UTF-8, empty lines, wrong shapes: an error each, the connection stays.
    c.send_raw("\u{0}").await.unwrap();
    assert!(matches!(recv(&mut c).await, HelperMsg::Error { .. }));
    let mut raw = Client::connect_raw(&sock).await.unwrap();
    raw.send_raw_bytes(
        b"{\"type\":\"hello\",\"proto\":1,\"client\":\"cli\"}\n\xff\xfe\n\n{\"type\":\"enqueue\"}\n",
    )
    .await
    .unwrap();
    assert!(matches!(recv(&mut raw).await, HelperMsg::Error { .. }), "not UTF-8");
    assert!(matches!(recv(&mut raw).await, HelperMsg::Error { .. }), "enqueue without jobs");
    // Half a line, then gone.
    raw.send_raw_bytes(b"{\"type\":\"sta").await.unwrap();
    drop(raw);

    // Nonsense jobs fail with a code; nothing crashes.
    c.send(&ClientMsg::Subscribe).await.unwrap();
    let nonsense = vec![
        JobSpec { inputs: vec![], ..convert(Path::new("/x"), "jpg") },
        convert(&tmp.path().join("missing.png"), "jpg"),
        convert(&png_in(tmp.path()), "no-such-format"),
        JobSpec { op: Op::Extract, ..convert(Path::new("/dev/null"), "zip") },
    ];
    c.send(&ClientMsg::Enqueue { jobs: nonsense, tag: Some("n".into()) }).await.unwrap();
    let ids = loop {
        if let HelperMsg::Accepted { job_ids, tag: Some(_), .. } = recv(&mut c).await {
            break job_ids;
        }
    };
    assert_eq!(ids.len(), 4);
    let mut left: std::collections::BTreeSet<JobId> = ids.into_iter().collect();
    while !left.is_empty() {
        match recv(&mut c).await {
            HelperMsg::Failed { job_id, .. } => {
                left.remove(&job_id);
            }
            HelperMsg::Done { job_id, .. } => assert!(!left.contains(&job_id), "nonsense job succeeded"),
            _ => {}
        }
    }

    // Many clients at once.
    let mut tasks = Vec::new();
    for _ in 0..64 {
        let sock = sock.clone();
        tasks.push(tokio::spawn(async move {
            let mut c = connect(&sock).await;
            c.send(&ClientMsg::Status).await.unwrap();
            matches!(recv(&mut c).await, HelperMsg::Status { .. })
        }));
    }
    for t in tasks {
        assert!(t.await.unwrap());
    }

    // An endless line is cut off (and doesn't grow the helper without bound).
    let mut big = connect(&sock).await;
    let chunk = vec![b'a'; 1 << 20];
    let mut cut = false;
    for _ in 0..(spindle_helper::server::MAX_LINE >> 20) + 2 {
        if big.send_raw_bytes(&chunk).await.is_err() {
            cut = true;
            break;
        }
    }
    if !cut {
        let m = tokio::time::timeout(Duration::from_secs(10), big.recv()).await.expect("reply");
        assert!(matches!(m, Ok(Some(HelperMsg::Error { .. })) | Ok(None) | Err(_)), "{m:?}");
    }

    let mut c2 = connect(&sock).await;
    c2.send(&ClientMsg::Status).await.unwrap();
    assert!(matches!(recv(&mut c2).await, HelperMsg::Status { .. }), "helper still serves");
}

/// The desktop app's client layer against the real helper: its subscription keeps the helper
/// past the idle timeout, a killed helper is reported and replaced by a new one the app
/// starts itself, jobs flow into the app's model, and closing the app lets the helper exit.
#[tokio::test(flavor = "multi_thread")]
async fn app_client_keeps_helper_alive_and_restarts_it() {
    use spindle_app::client::{self, Command as AppCmd, Event};
    use spindle_app::jobs::JobModel;
    use spindle_core::protocol::JobState;

    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("a.sock");
    let state = sock.with_extension("state");
    let mut first = start_helper(&sock, &[("SPINDLE_IDLE_MS", "400")]);
    let _ = connect(&sock).await;

    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let (ep, st) = (sock.clone(), state.clone());
    let handle = client::spawn(
        move || {
            let (ep, st) = (ep.clone(), st.clone());
            async move {
                Client::connect_or_start_with(&ep, Path::new(BIN), ClientKind::App, |cmd| {
                    cmd.env("SPINDLE_IDLE_MS", "400").env("SPINDLE_STATE_DIR", &st);
                })
                .await
            }
        },
        move |e| {
            let _ = tx.send(e);
        },
    )
    .unwrap();
    let next = async |events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>| {
        tokio::time::timeout(Duration::from_secs(20), events.recv()).await.expect("event in time").unwrap()
    };
    // Connection changes only (each connect also brings a `status` reply).
    let link = async |events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>| loop {
        let e = tokio::time::timeout(Duration::from_secs(20), events.recv())
            .await
            .expect("event in time")
            .unwrap();
        if !matches!(e, Event::Msg(_)) {
            return e;
        }
    };
    assert_eq!(link(&mut events).await, Event::Connected);

    // Subscribed app = busy helper: still there after 3x its idle time.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(first.child.try_wait().unwrap().is_none(), "helper idled out under an open app");

    // Kill it: the app says so once, starts a new helper and reconnects.
    first.child.kill().unwrap();
    let _ = first.child.wait();
    assert!(matches!(link(&mut events).await, Event::Disconnected(_)));
    assert_eq!(link(&mut events).await, Event::Connected);

    // A job through the new helper lands in the app's model.
    let input = png_in(tmp.path());
    let mut model = JobModel::default();
    let jobs = vec![convert(&input, "jpg")];
    model.note_request("t1", jobs.clone());
    assert!(handle.send(AppCmd::Enqueue { tag: "t1".into(), jobs }));
    let job = loop {
        if let Event::Msg(m) = next(&mut events).await {
            model.apply(m);
        }
        if let Some(j) = model.jobs().first().filter(|j| j.state.is_terminal() && j.target.is_some()) {
            break j.clone();
        }
    };
    assert_eq!(job.state, JobState::Done, "{job:?}");
    assert_eq!(job.target.as_deref(), Some("jpg"));
    assert_eq!(job.input, input);
    assert!(job.output.as_ref().is_some_and(|o| o.exists()));

    // App closed: the new helper idles out.
    drop(handle);
    let deadline = Instant::now() + Duration::from_secs(5);
    while sock.exists() {
        assert!(Instant::now() < deadline, "helper did not exit after the app closed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A one-file ZIP with legacy PKWARE encryption (ZipCrypto, stored), which libarchive reads.
/// Built here because no fixture is encrypted (the AES tool comes in phase 10).
fn zipcrypto(name: &str, data: &[u8], password: &str) -> Vec<u8> {
    let table: Vec<u32> = (0..256u32)
        .map(|n| (0..8).fold(n, |c, _| if c & 1 == 1 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }))
        .collect();
    let crc_byte = |crc: u32, b: u8| table[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8);
    let crc = !data.iter().fold(!0u32, |c, b| crc_byte(c, *b));
    let mut k = [0x1234_5678u32, 0x2345_6789, 0x3456_7890];
    let update = |k: &mut [u32; 3], p: u8| {
        k[0] = crc_byte(k[0], p);
        k[1] = (k[1].wrapping_add(k[0] & 0xff)).wrapping_mul(134_775_813).wrapping_add(1);
        k[2] = crc_byte(k[2], (k[1] >> 24) as u8);
    };
    for b in password.bytes() {
        update(&mut k, b);
    }
    let mut header = [0x5Au8; 12];
    header[11] = (crc >> 24) as u8; // check byte
    let mut enc = Vec::new();
    for p in header.iter().chain(data) {
        let t = (k[2] | 2) & 0xffff;
        enc.push(p ^ ((t.wrapping_mul(t ^ 1) >> 8) & 0xff) as u8);
        update(&mut k, *p);
    }
    let (n, size, usize_) = (name.len() as u16, enc.len() as u32, data.len() as u32);
    let mut z = Vec::new();
    let common = |z: &mut Vec<u8>| {
        // version needed, flags (encrypted), method (stored), time, date, crc, sizes, name len
        for v in [20u16, 1, 0, 0, 0x5021] {
            z.extend(v.to_le_bytes());
        }
        z.extend(crc.to_le_bytes());
        z.extend(size.to_le_bytes());
        z.extend(usize_.to_le_bytes());
        z.extend(n.to_le_bytes());
        z.extend(0u16.to_le_bytes()); // extra len
    };
    z.extend(0x0403_4b50u32.to_le_bytes());
    common(&mut z);
    z.extend(name.as_bytes());
    z.extend(&enc);
    let cd = z.len() as u32;
    z.extend(0x0201_4b50u32.to_le_bytes());
    z.extend(20u16.to_le_bytes()); // version made by
    common(&mut z);
    for v in [0u16, 0, 0] {
        z.extend(v.to_le_bytes()); // comment len, disk, internal attrs
    }
    z.extend(0u32.to_le_bytes()); // external attrs
    z.extend(0u32.to_le_bytes()); // local header offset
    z.extend(name.as_bytes());
    let cd_len = z.len() as u32 - cd;
    z.extend(0x0605_4b50u32.to_le_bytes());
    for v in [0u16, 0, 1, 1] {
        z.extend(v.to_le_bytes());
    }
    z.extend(cd_len.to_le_bytes());
    z.extend(cd.to_le_bytes());
    z.extend(0u16.to_le_bytes());
    z
}

/// Step 3 (Convert screen) end to end, without the window: rows from `convert::List`, Start's
/// requests through the app's connection, events into `JobModel`. A mixed drop (image, audio,
/// folder, encrypted ZIP): conversions finish, the ZIP asks for a password (wrong -> asks
/// again on the same row, right -> extracted), and a folder over 500 files is refused until
/// the app confirms (`many_files`, honoured for the app only).
#[tokio::test(flavor = "multi_thread")]
async fn app_convert_screen_requests_end_to_end() {
    use spindle_app::client::{self, Command as AppCmd, Event};
    use spindle_app::convert::{self as conv, List};
    use spindle_app::jobs::{Change, JobModel};
    use spindle_core::protocol::{JobState, Refusal};
    use spindle_core::{Capabilities, Detected, Format};

    fn every_pair(d: Detected) -> Vec<Format> {
        spindle_core::convert_targets(d, Capabilities { office: false })
    }

    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("c.sock");
    let _helper = start_helper(&sock, &[]);
    let _ = connect(&sock).await;
    let work = tmp.path().join("in");
    std::fs::create_dir(&work).unwrap();
    let png = png_in(&work);
    let mp3 = work.join("tone.mp3");
    std::fs::copy(fixtures().join("audio/tone.mp3"), &mp3).unwrap();
    let pics = work.join("Pics");
    std::fs::create_dir(&pics).unwrap();
    for n in ["a.png", "b.png"] {
        std::fs::copy(fixtures().join("images/photo.png"), pics.join(n)).unwrap();
    }
    let zip = work.join("secret.zip");
    std::fs::write(&zip, zipcrypto("note.txt", b"hello from the vault\n", "open sesame")).unwrap();

    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let ep = sock.clone();
    let handle = client::spawn(
        move || {
            let ep = ep.clone();
            async move { Client::connect(&ep, ClientKind::App).await }
        },
        move |e| {
            let _ = tx.send(e);
        },
    )
    .unwrap();

    // The screen: add the drop, "All to JPG" (image + folder), MP3 row to WAV, Start.
    let mut list = List::new(every_pair);
    assert_eq!(list.add([png.clone(), mp3.clone(), pics.clone(), zip.clone()]), 4);
    list.set_all(Format::Jpeg);
    let wav = list.items()[1].choices().iter().position(|c| c == "WAV").unwrap();
    list.set_choice(1, wav);
    let requests = list.requests();
    assert_eq!(requests.len(), 4, "jpg files, wav, extract, folder: {requests:#?}");
    let mut model = JobModel::default();
    for (n, r) in requests.into_iter().enumerate() {
        let tag = format!("s{n}");
        model.note_request(tag.clone(), r.jobs.clone());
        assert!(handle.send(AppCmd::Enqueue { tag, jobs: r.jobs }));
    }

    // Feed events until `done(model, change)` says so.
    let mut pump = async |model: &mut JobModel, done: &mut dyn FnMut(&JobModel, &Change) -> bool| loop {
        let e = tokio::time::timeout(Duration::from_secs(30), events.recv())
            .await
            .expect("event in time")
            .unwrap();
        let Event::Msg(m) = e else { continue };
        for c in model.apply(m) {
            if done(model, &c) {
                return c;
            }
        }
    };
    let finished = |m: &JobModel| m.jobs().iter().filter(|j| j.state.is_terminal()).count();

    // 5 jobs: photo, tone, Pics/a, Pics/b, secret.zip (asks for a password).
    let mut asked = None;
    pump(&mut model, &mut |m, c| {
        if let Change::NeedsPassword(i) = c {
            asked = Some(*i);
        }
        asked.is_some() && m.jobs().len() == 5 && finished(m) == 5
    })
    .await;
    let row = asked.unwrap();
    let zip_job = model.jobs()[row].clone();
    assert_eq!(zip_job.input, zip);
    for j in model.jobs().iter().filter(|j| j.input != zip) {
        assert_eq!(j.state, JobState::Done, "{j:?}");
        assert!(j.output.as_ref().is_some_and(|o| o.exists()), "{j:?}");
    }
    let folder_jobs: Vec<_> = model.jobs().iter().filter(|j| j.input.starts_with(&pics)).collect();
    assert_eq!(folder_jobs.len(), 2);
    assert!(folder_jobs.iter().all(|j| j.target.as_deref() == Some("jpg") && j.spec.is_none()));
    assert!(work.join("Pics (JPG)/a.jpg").exists());
    assert!(work.join("photo.jpg").exists() && work.join("tone.wav").exists());

    // Wrong password: asked again, same row, nothing extracted.
    let spec = zip_job.spec.clone().expect("our extraction keeps its spec");
    assert!(!spec.options.contains_key("password"));
    model.note_retry("p1", spec.clone(), zip_job.id);
    handle.send(AppCmd::Enqueue { tag: "p1".into(), jobs: vec![conv::with_password(spec.clone(), "nope")] });
    let c = pump(&mut model, &mut |_, c| matches!(c, Change::NeedsPassword(_))).await;
    assert_eq!(c, Change::NeedsPassword(row));
    assert_eq!(model.jobs().len(), 5, "a retry reuses its row");
    let again = model.jobs()[row].clone();
    assert_ne!(again.id, zip_job.id);
    assert!(!work.join("secret").exists() && !work.join("note.txt").exists());

    // Right password: extracted (smart: the single file lands next to the archive).
    model.note_retry("p2", spec.clone(), again.id);
    handle.send(AppCmd::Enqueue { tag: "p2".into(), jobs: vec![conv::with_password(spec, "open sesame")] });
    pump(&mut model, &mut |m, _| m.jobs()[row].state.is_terminal() && m.jobs()[row].id != again.id).await;
    let done = &model.jobs()[row];
    assert_eq!(done.state, JobState::Done, "{done:?}");
    let out = done.output.clone().unwrap();
    let text = if out.is_dir() { out.join("note.txt") } else { out };
    assert_eq!(std::fs::read(text).unwrap(), b"hello from the vault\n");

    // A folder over 500 files: refused with a reason the app acts on; a menu client asking
    // for `many_files` is still refused; the app's confirmed resend is accepted.
    let big = work.join("Big");
    std::fs::create_dir(&big).unwrap();
    for i in 0..=spindle_helper::folder::MAX_FOLDER_FILES {
        std::fs::write(big.join(format!("{i}.png")), b"").unwrap();
    }
    let mut list = List::new(every_pair);
    list.add([big.clone()]);
    list.set_all(Format::Jpeg);
    let jobs = list.requests().remove(0).jobs;
    assert_eq!(
        (jobs[0].target.as_deref(), jobs[0].options["contents"].as_str()),
        (Some("jpg"), Some("image"))
    );
    model.note_request("big", jobs.clone());
    handle.send(AppCmd::Enqueue { tag: "big".into(), jobs: jobs.clone() });
    let c = pump(&mut model, &mut |_, c| matches!(c, Change::Refused { .. })).await;
    let Change::Refused { reason, jobs: back, .. } = c else { unreachable!() };
    assert_eq!(reason, Some(Refusal::TooManyFiles));
    assert_eq!(back, jobs);
    assert!(!work.join("Big (JPG)").exists(), "nothing created for a refusal");

    let mut confirmed = back;
    conv::confirm_many(&mut confirmed);
    let mut menu = connect(&sock).await;
    let mut as_menu = Client::connect(&sock, ClientKind::Menu).await.unwrap();
    as_menu.send(&ClientMsg::Enqueue { jobs: confirmed.clone(), tag: None }).await.unwrap();
    assert!(
        matches!(recv(&mut as_menu).await, HelperMsg::Error { reason: Some(Refusal::TooManyFiles), .. }),
        "many_files is for the app only"
    );
    let rows_before = model.jobs().len();
    model.note_request("big2", confirmed.clone());
    handle.send(AppCmd::Enqueue { tag: "big2".into(), jobs: confirmed });
    pump(&mut model, &mut |m, _| {
        m.jobs().len() == rows_before + spindle_helper::folder::MAX_FOLDER_FILES + 1
    })
    .await;
    // Don't convert 501 empty files: cancel them.
    menu.send(&ClientMsg::Cancel { job_id: None, all: true }).await.unwrap();
    drop(handle);
}

/// Queue screen through the app's client layer against a real helper with a slow worker:
/// Cancel stops a running job, Retry sends the same spec again (the new job takes over the
/// row and finishes), and closing the app never cancels: a running job still completes.
#[tokio::test(flavor = "multi_thread")]
async fn app_queue_cancel_retry_and_close_keep_running() {
    use spindle_app::client::{self, Command as AppCmd, Event};
    use spindle_app::jobs::JobModel;
    use spindle_core::protocol::JobState;

    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("q.sock");
    let _h = start_helper(&sock, &[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    let _ = connect(&sock).await;
    let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let ep = sock.clone();
    let handle = client::spawn(
        move || {
            let ep = ep.clone();
            async move { Client::connect(&ep, ClientKind::App).await }
        },
        move |e| {
            let _ = tx.send(e);
        },
    )
    .unwrap();
    let mut model = JobModel::default();
    // Feed events into the model until `done` holds for it.
    async fn until(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<Event>,
        model: &mut JobModel,
        done: impl Fn(&JobModel) -> bool,
    ) {
        while !done(model) {
            let e = tokio::time::timeout(Duration::from_secs(20), events.recv())
                .await
                .expect("event in time")
                .unwrap();
            if let Event::Msg(m) = e {
                model.apply(m);
            }
        }
    }
    let state = |m: &JobModel| m.jobs().first().map(|j| j.state);

    // Cancel a running job.
    let input = png_in(tmp.path());
    let jobs = vec![convert(&input, "jpg")];
    model.note_request("t1", jobs.clone());
    assert!(handle.send(AppCmd::Enqueue { tag: "t1".into(), jobs }));
    until(&mut events, &mut model, |m| state(m) == Some(JobState::Running)).await;
    let first = model.jobs()[0].id;
    assert!(model.jobs()[0].cancellable());
    assert!(handle.send(AppCmd::Cancel { job_id: Some(first), all: false }));
    until(&mut events, &mut model, |m| state(m) == Some(JobState::Cancelled)).await;
    assert!(model.jobs()[0].retryable());
    assert!(!input.with_extension("jpg").exists(), "cancelled: nothing written");

    // Retry: same row, new job, finishes.
    let spec = model.retry(first, "t2").expect("retryable");
    assert!(handle.send(AppCmd::Enqueue { tag: "t2".into(), jobs: vec![spec] }));
    until(&mut events, &mut model, |m| {
        m.jobs().first().is_some_and(|j| j.id != first && j.state == JobState::Done)
    })
    .await;
    assert_eq!(model.jobs().len(), 1, "the retry took over the row");
    let out = model.jobs()[0].shown_output().expect("output").to_path_buf();
    assert!(out.exists(), "{out:?}");

    // Close the app while a job runs: it still finishes.
    let second = tmp.path().join("second.png");
    std::fs::copy(&input, &second).unwrap();
    let jobs = vec![convert(&second, "webp")];
    model.note_request("t3", jobs.clone());
    assert!(handle.send(AppCmd::Enqueue { tag: "t3".into(), jobs }));
    until(&mut events, &mut model, |m| {
        m.jobs().iter().any(|j| j.input == second && j.state == JobState::Running)
    })
    .await;
    drop(handle);
    let expected = second.with_extension("webp");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !expected.exists() {
        assert!(Instant::now() < deadline, "job was cancelled when the app closed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// History screen: the app reads `history.db` read-only; `clear_history` goes through the
/// helper (the only writer), drops finished jobs and keeps a running one.
#[tokio::test(flavor = "multi_thread")]
async fn clear_history_through_the_helper() {
    use spindle_core::protocol::JobState;
    use spindle_helper::history::{Filter, History};
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("h.sock");
    let _h = start_helper(&sock, &[("SPINDLE_WORKER_TEST", "slow"), ("SPINDLE_HEARTBEAT_MS", "200")]);
    let mut c = connect(&sock).await;
    c.send(&ClientMsg::Subscribe).await.unwrap();
    let input = png_in(tmp.path());
    c.send(&ClientMsg::Enqueue { jobs: vec![convert(&input, "jpg")], tag: None }).await.unwrap();
    let HelperMsg::Accepted { job_ids, .. } = recv(&mut c).await else { panic!("accepted") };
    assert!(matches!(final_of(&mut c, job_ids[0]).await, HelperMsg::Done { .. }));
    // A second job, still running (slow worker) while the history is cleared.
    let second = tmp.path().join("second.png");
    std::fs::copy(&input, &second).unwrap();
    c.send(&ClientMsg::Enqueue { jobs: vec![convert(&second, "webp")], tag: None }).await.unwrap();
    let running = loop {
        if let HelperMsg::Progress { job_id, state: JobState::Running, .. } = recv(&mut c).await {
            break job_id;
        }
    };
    let db = sock.with_extension("state").join("history.db");
    let reader = History::open_read_only(&db).unwrap();
    assert_eq!(reader.count(Filter::Done), 1);
    c.send(&ClientMsg::ClearHistory).await.unwrap();
    loop {
        match recv(&mut c).await {
            HelperMsg::HistoryCleared { count } => {
                assert_eq!(count, 1);
                break;
            }
            HelperMsg::Done { .. } | HelperMsg::Failed { .. } => panic!("finished before the clear"),
            _ => {}
        }
    }
    assert_eq!(reader.count(Filter::All), 1, "the running job stays");
    assert!(input.with_extension("jpg").exists(), "files are never touched");
    assert!(matches!(final_of(&mut c, running).await, HelperMsg::Done { .. }));
    assert_eq!(reader.count(Filter::Done), 1, "it lands in the history afterwards");
}

/// Settings screen (step 7): the app saves `settings.json` and sends `reload_settings`; new
/// jobs use the new values without a helper restart (recursive folders, output folder, idle
/// time), a broken file is reported and changes nothing, and app jobs don't notify while the
/// app has focus (cleared when it disconnects).
#[tokio::test(flavor = "multi_thread")]
async fn settings_reload_and_app_focus() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("s.sock");
    let state = sock.with_extension("state");
    // Debug + SPINDLE_STATE_DIR: the helper's config folder is `<state>/config`.
    let config = state.join("config");
    std::fs::create_dir_all(&config).unwrap();
    let mut h = start_helper(&sock, &[]);
    // Never `connect_or_start` here: losing the race to our helper would start one without
    // this test's state/config dirs (it would read the user's real settings and history).
    let _ = connect(&sock).await;
    let mut app = Client::connect(&sock, ClientKind::App).await.unwrap();
    app.send(&ClientMsg::Subscribe).await.unwrap();

    async fn reload(c: &mut Client) -> Option<String> {
        c.send(&ClientMsg::ReloadSettings).await.unwrap();
        loop {
            if let HelperMsg::SettingsReloaded { problem } = recv(c).await {
                return problem;
            }
        }
    }
    async fn accepted(c: &mut Client) -> Vec<JobId> {
        loop {
            if let HelperMsg::Accepted { job_ids, tag: Some(_), .. } = recv(c).await {
                return job_ids;
            }
        }
    }
    let folder_job = |dir: &Path| {
        let mut s = convert(dir, "jpg");
        s.options.insert("contents".into(), "image".into());
        s
    };

    // A folder with one image on top and one in a subfolder.
    let photos = tmp.path().join("Photos");
    std::fs::create_dir_all(photos.join("sub")).unwrap();
    for p in [photos.join("a.png"), photos.join("sub/b.png")] {
        std::fs::copy(fixtures().join("images/photo.png"), p).unwrap();
    }
    app.send(&ClientMsg::Enqueue { jobs: vec![folder_job(&photos)], tag: Some("t1".into()) }).await.unwrap();
    let top = accepted(&mut app).await;
    assert_eq!(top.len(), 1, "default: top level only");
    final_of(&mut app, top[0]).await;

    // Recursive + an output folder, applied live.
    let out = tmp.path().join("Results");
    std::fs::write(
        config.join("settings.json"),
        serde_json::json!({"recursive_folders": true, "output": "folder", "output_folder": out, "from_the_future": 1})
            .to_string(),
    )
    .unwrap();
    assert_eq!(reload(&mut app).await, None);
    app.send(&ClientMsg::Enqueue { jobs: vec![folder_job(&photos)], tag: Some("t2".into()) }).await.unwrap();
    let deep = accepted(&mut app).await;
    assert_eq!(deep.len(), 2, "subfolders now included");
    // Both at once: they may finish in either order.
    let mut left = deep.clone();
    while !left.is_empty() {
        match recv(&mut app).await {
            HelperMsg::Done { job_id, output, .. } if left.contains(&job_id) => {
                assert!(output.0.starts_with(&out), "{:?} not under the output folder", output.0);
                left.retain(|i| *i != job_id);
            }
            HelperMsg::Failed { job_id, detail, .. } if left.contains(&job_id) => {
                panic!("failed: {detail:?}")
            }
            _ => {}
        }
    }
    let single = png_in(tmp.path());
    app.send(&ClientMsg::Enqueue { jobs: vec![convert(&single, "webp")], tag: Some("t3".into()) })
        .await
        .unwrap();
    let id = accepted(&mut app).await[0];
    let HelperMsg::Done { output, .. } = final_of(&mut app, id).await else { panic!("done") };
    assert_eq!(output.0.parent(), Some(out.as_path()), "a single file goes there too");

    // Focus: the app's own jobs stay silent while it has focus.
    let log = state.join("notifications.jsonl");
    let count = |log: &Path| std::fs::read_to_string(log).map(|t| t.lines().count()).unwrap_or(0);
    let before = count(&log);
    app.send(&ClientMsg::AppFocus { focused: true }).await.unwrap();
    app.send(&ClientMsg::Enqueue { jobs: vec![convert(&single, "jpg")], tag: Some("t4".into()) })
        .await
        .unwrap();
    let id = accepted(&mut app).await[0];
    final_of(&mut app, id).await;
    assert_eq!(count(&log), before, "no notification while focused");
    app.send(&ClientMsg::AppFocus { focused: false }).await.unwrap();
    app.send(&ClientMsg::Enqueue { jobs: vec![convert(&single, "bmp")], tag: Some("t5".into()) })
        .await
        .unwrap();
    let id = accepted(&mut app).await[0];
    final_of(&mut app, id).await;
    assert_eq!(count(&log), before + 1, "notifies again once unfocused");
    // A focused app that goes away doesn't keep notifications off.
    app.send(&ClientMsg::AppFocus { focused: true }).await.unwrap();
    drop(app);
    let mut app = Client::connect(&sock, ClientKind::App).await.unwrap();
    app.send(&ClientMsg::Subscribe).await.unwrap();
    app.send(&ClientMsg::Enqueue { jobs: vec![convert(&single, "tiff")], tag: Some("t6".into()) })
        .await
        .unwrap();
    let id = accepted(&mut app).await[0];
    final_of(&mut app, id).await;
    assert_eq!(count(&log), before + 2, "focus cleared on disconnect");

    // A broken file: reported, nothing changes (defaults apply).
    std::fs::write(config.join("settings.json"), "{not json").unwrap();
    assert!(reload(&mut app).await.is_some_and(|p| p.contains("settings.json")));

    // Idle time from the settings: a short one makes the idle helper exit without a restart.
    std::fs::write(config.join("settings.json"), r#"{"idle_timeout_s": 5}"#).unwrap();
    assert_eq!(reload(&mut app).await, None);
    drop(app);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if h.child.try_wait().unwrap().is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "helper ignored the new idle time");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
