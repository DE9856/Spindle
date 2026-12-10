//! IPC server: NDJSON over a local socket (`CLAUDE.md` Protocol), many clients at once.
//!
//! Each connection starts with `hello{proto:1}`. Requests: `enqueue` -> `accepted`,
//! `cancel` -> `cancelled`, `status` -> `status`, `targets` -> `targets`, `subscribe` -> every
//! helper event from then on. Bad lines get an `error` reply; the connection stays open.
//! One helper per endpoint: a second one finds the first alive and exits. The helper exits
//! after `idle` with no jobs and no subscribers (an open app subscribes, keeping it alive).

use crate::Helper;
use crate::shared::Shared;
use interprocess::local_socket::tokio::{Stream, prelude::*};
use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
use spindle_core::protocol::{ClientKind, ClientMsg, HelperMsg, PROTO_VERSION, from_line, to_line};
use spindle_core::{Detected, Format};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub endpoint: PathBuf,
    /// Exit after this long with no jobs and no subscribed clients (`CLAUDE.md`: 5 min).
    pub idle: Duration,
}

pub(crate) fn name(endpoint: &Path) -> io::Result<interprocess::local_socket::Name<'static>> {
    spindle_platform::ipc_name(endpoint).to_fs_name::<GenericFilePath>()
}

/// Bind the endpoint. `Ok(None)`: another helper already answers there.
async fn bind(endpoint: &Path) -> io::Result<Option<interprocess::local_socket::tokio::Listener>> {
    match ListenerOptions::new().name(name(endpoint)?).create_tokio() {
        Ok(l) => Ok(Some(l)),
        // Windows: a pipe name another process already serves gives "access denied".
        Err(e)
            if e.kind() == io::ErrorKind::AddrInUse
                || (cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied) =>
        {
            if Stream::connect(name(endpoint)?).await.is_ok() {
                return Ok(None); // alive: single instance
            }
            if cfg!(windows) {
                return Err(e); // pipes vanish with their server: nothing stale to take over
            }
            // Stale socket left by a crashed helper: take the name over.
            ListenerOptions::new().name(name(endpoint)?).try_overwrite(true).create_tokio().map(Some)
        }
        Err(e) => Err(e),
    }
}

/// Run until idle. Returns `Ok(false)` if another helper was already serving `endpoint`.
pub async fn serve(helper: Helper, cfg: ServerConfig) -> io::Result<bool> {
    let Some(listener) = bind(&cfg.endpoint).await? else { return Ok(false) };
    let subscribers = Arc::new(AtomicUsize::new(0));
    let mut busy_at = Instant::now();
    let mut tick =
        tokio::time::interval((cfg.idle / 10).clamp(Duration::from_millis(20), Duration::from_secs(1)));
    loop {
        tokio::select! {
            conn = listener.accept() => match conn {
                Ok(conn) => {
                    // Unix pid_t is i32, Windows already u32.
                    #[allow(clippy::unnecessary_cast)]
                    let peer = conn.peer_creds().ok().and_then(|c| c.pid()).map(|p| p as u32);
                    if let Some(pid) = peer
                        && helper.is_worker(pid)
                    {
                        eprintln!("spindle helper: refused a connection from worker process {pid}");
                        drop(conn);
                        continue;
                    }
                    busy_at = Instant::now();
                    let (h, subs) = (helper.clone(), subscribers.clone());
                    tokio::spawn(async move { connection(conn, h, subs).await });
                }
                Err(e) => eprintln!("spindle helper: accept: {e}"),
            },
            _ = tick.tick() => {
                if helper.active() > 0 || subscribers.load(Ordering::Relaxed) > 0 {
                    busy_at = Instant::now();
                } else if busy_at.elapsed() >= helper.idle().unwrap_or(cfg.idle) {
                    break;
                }
            }
        }
    }
    drop(listener); // name reclamation removes the socket file
    Ok(true)
}

fn targets_for(helper: &Helper, mime: Option<&str>, path: Option<&Path>) -> Result<Vec<Format>, String> {
    // By MIME type or file name only: the helper never opens user files.
    let format = match (mime, path) {
        (Some(m), _) => Format::from_mime(m).ok_or_else(|| format!("unknown MIME type `{m}`"))?,
        (None, Some(p)) => {
            crate::ext_format(p).ok_or_else(|| format!("unknown file type: {}", p.display()))?
        }
        (None, None) => return Err("targets needs `mime` or `path`".into()),
    };
    Ok(helper.targets(Detected { format, animated: false }))
}

/// Longest request line accepted (a 500-file enqueue with long paths is ~1 MB). A client
/// sending more without a newline is cut off instead of growing the helper's memory.
pub const MAX_LINE: usize = 16 * 1024 * 1024;

enum Line {
    Text(String),
    /// Not UTF-8: answered with an error, the connection stays.
    Garbage,
    /// Too long, closed or broken: the connection ends.
    TooLong,
    End,
}

async fn read_line<R: AsyncBufRead + Unpin>(r: &mut R, buf: &mut Vec<u8>) -> Line {
    buf.clear();
    match r.take(MAX_LINE as u64 + 1).read_until(b'\n', buf).await {
        Ok(0) | Err(_) => Line::End,
        Ok(_) if buf.len() > MAX_LINE => Line::TooLong,
        Ok(_) => match std::str::from_utf8(buf) {
            Ok(t) => Line::Text(t.trim_end_matches(['\n', '\r']).to_owned()),
            Err(_) => Line::Garbage,
        },
    }
}

async fn writer(mut half: Shared, mut rx: mpsc::UnboundedReceiver<String>) {
    while let Some(line) = rx.recv().await {
        if half.write_all(line.as_bytes()).await.is_err() {
            return;
        }
    }
}

async fn connection(conn: Stream, helper: Helper, subscribers: Arc<AtomicUsize>) {
    let shared = Shared(Arc::new(conn));
    let (recv, send) = (shared.clone(), shared);
    let (tx, rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(writer(send, rx));
    let reply = |m: &HelperMsg| {
        let _ = tx.send(to_line(m));
    };
    let mut reader = BufReader::new(recv);
    let mut buf = Vec::new();

    // Handshake.
    let client = match read_line(&mut reader, &mut buf).await {
        Line::Text(l) => match from_line::<ClientMsg>(&l) {
            Ok(ClientMsg::Hello { proto, client }) if proto == PROTO_VERSION => client,
            Ok(ClientMsg::Hello { proto, .. }) => {
                reply(&HelperMsg::error(format!(
                    "protocol {proto} not supported (helper speaks {PROTO_VERSION})"
                )));
                drop(tx);
                let _ = writer.await;
                return;
            }
            _ => {
                reply(&HelperMsg::error("first message must be hello"));
                drop(tx);
                let _ = writer.await;
                return;
            }
        },
        _ => return,
    };

    let mut forwarder: Option<tokio::task::JoinHandle<()>> = None;
    // This (app) connection said its window has focus: undone when it closes, so a crashed
    // app can't silence notifications.
    let mut app_focused = false;
    loop {
        let line = match read_line(&mut reader, &mut buf).await {
            Line::Text(l) => l,
            Line::Garbage => {
                reply(&HelperMsg::error("bad request: not UTF-8"));
                continue;
            }
            Line::TooLong => {
                reply(&HelperMsg::error(format!("request longer than {MAX_LINE} bytes")));
                break;
            }
            Line::End => break,
        };
        if line.is_empty() {
            continue;
        }
        let msg = match from_line::<ClientMsg>(&line) {
            Ok(m) => m,
            Err(e) => {
                reply(&HelperMsg::error(format!("bad request: {e}")));
                continue;
            }
        };
        match msg {
            ClientMsg::Hello { .. } => reply(&HelperMsg::error("already said hello")),
            ClientMsg::Enqueue { jobs, tag } => match helper.submit(jobs, client) {
                Ok(s) => reply(&HelperMsg::Accepted { job_ids: s.ids, tag, inputs: s.inputs }),
                Err(r) => reply(&HelperMsg::Error { message: r.message, tag, reason: r.reason }),
            },
            ClientMsg::Cancel { job_id, all } => {
                let count = helper.cancel(job_id, all);
                reply(&HelperMsg::Cancelled { count });
            }
            ClientMsg::Status => reply(&HelperMsg::Status { jobs: helper.status() }),
            ClientMsg::ClearHistory => reply(&HelperMsg::HistoryCleared { count: helper.clear_history() }),
            ClientMsg::ReloadSettings => {
                let (settings, problem) = spindle_platform::load_settings();
                if let Some(p) = &problem {
                    eprintln!("spindle helper: settings ignored ({p})");
                }
                helper.apply_settings(&settings);
                reply(&HelperMsg::SettingsReloaded { problem });
            }
            // Only the app's own focus matters (its jobs are the ones it shows).
            ClientMsg::AppFocus { focused } if client == ClientKind::App => {
                app_focused = focused;
                helper.set_app_focused(focused);
            }
            ClientMsg::AppFocus { .. } => {}
            ClientMsg::Targets { mime, path } => {
                match targets_for(&helper, mime.as_deref(), path.as_ref().map(|p| p.0.as_path())) {
                    Ok(targets) => reply(&HelperMsg::Targets { targets }),
                    Err(message) => reply(&HelperMsg::error(message)),
                }
            }
            ClientMsg::Subscribe => {
                if forwarder.is_none() {
                    // Subscribe *now*, before any later enqueue on this connection, so no
                    // event of those jobs can be missed.
                    let mut rx = helper.subscribe();
                    subscribers.fetch_add(1, Ordering::Relaxed);
                    let tx = tx.clone();
                    forwarder = Some(tokio::spawn(async move {
                        loop {
                            match rx.recv().await {
                                Ok(m) => {
                                    if tx.send(to_line(&m)).is_err() {
                                        return;
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(n)) => {
                                    let m = HelperMsg::error(format!("missed {n} events (client too slow)"));
                                    let _ = tx.send(to_line(&m));
                                }
                                Err(broadcast::error::RecvError::Closed) => return,
                            }
                        }
                    }));
                }
            }
        }
    }
    if let Some(f) = forwarder {
        f.abort();
        subscribers.fetch_sub(1, Ordering::Relaxed);
    }
    if app_focused {
        helper.set_app_focused(false);
    }
    drop(tx);
    let _ = writer.await;
}
