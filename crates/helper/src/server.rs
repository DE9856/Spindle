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
use khepri_core::matrix::convert_targets;
use khepri_core::protocol::{ClientMsg, HelperMsg, PROTO_VERSION, from_line, to_line};
use khepri_core::{Detected, Format};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};
use tokio::time::Instant;

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub endpoint: PathBuf,
    /// Exit after this long with no jobs and no subscribed clients (`CLAUDE.md`: 5 min).
    pub idle: Duration,
}

fn name(endpoint: &Path) -> io::Result<interprocess::local_socket::Name<'_>> {
    endpoint.to_fs_name::<GenericFilePath>()
}

/// Bind the endpoint. `Ok(None)`: another helper already answers there.
async fn bind(endpoint: &Path) -> io::Result<Option<interprocess::local_socket::tokio::Listener>> {
    match ListenerOptions::new().name(name(endpoint)?).create_tokio() {
        Ok(l) => Ok(Some(l)),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            if Stream::connect(name(endpoint)?).await.is_ok() {
                return Ok(None); // alive: single instance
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
                    busy_at = Instant::now();
                    let (h, subs) = (helper.clone(), subscribers.clone());
                    tokio::spawn(async move { connection(conn, h, subs).await });
                }
                Err(e) => eprintln!("khepri helper: accept: {e}"),
            },
            _ = tick.tick() => {
                if helper.active() > 0 || subscribers.load(Ordering::Relaxed) > 0 {
                    busy_at = Instant::now();
                } else if busy_at.elapsed() >= cfg.idle {
                    break;
                }
            }
        }
    }
    drop(listener); // name reclamation removes the socket file
    Ok(true)
}

fn targets_for(mime: Option<&str>, path: Option<&Path>) -> Result<Vec<Format>, String> {
    // By MIME type or file name only: the helper never opens user files.
    let format = match (mime, path) {
        (Some(m), _) => Format::from_mime(m).ok_or_else(|| format!("unknown MIME type `{m}`"))?,
        (None, Some(p)) => {
            crate::ext_format(p).ok_or_else(|| format!("unknown file type: {}", p.display()))?
        }
        (None, None) => return Err("targets needs `mime` or `path`".into()),
    };
    Ok(convert_targets(Detected { format, animated: false }, khepri_platform::capabilities()))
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
    let mut lines = BufReader::new(recv).lines();

    // Handshake.
    match lines.next_line().await {
        Ok(Some(l)) => match from_line::<ClientMsg>(&l) {
            Ok(ClientMsg::Hello { proto, .. }) if proto == PROTO_VERSION => {}
            Ok(ClientMsg::Hello { proto, .. }) => {
                reply(&HelperMsg::Error {
                    message: format!("protocol {proto} not supported (helper speaks {PROTO_VERSION})"),
                });
                drop(tx);
                let _ = writer.await;
                return;
            }
            _ => {
                reply(&HelperMsg::Error { message: "first message must be hello".into() });
                drop(tx);
                let _ = writer.await;
                return;
            }
        },
        _ => return,
    }

    let mut forwarder: Option<tokio::task::JoinHandle<()>> = None;
    while let Ok(Some(line)) = lines.next_line().await {
        let msg = match from_line::<ClientMsg>(&line) {
            Ok(m) => m,
            Err(e) => {
                reply(&HelperMsg::Error { message: format!("bad request: {e}") });
                continue;
            }
        };
        match msg {
            ClientMsg::Hello { .. } => reply(&HelperMsg::Error { message: "already said hello".into() }),
            ClientMsg::Enqueue { jobs, tag } => {
                let job_ids = helper.enqueue(jobs);
                reply(&HelperMsg::Accepted { job_ids, tag });
            }
            ClientMsg::Cancel { job_id, all } => {
                let count = helper.cancel(job_id, all);
                reply(&HelperMsg::Cancelled { count });
            }
            ClientMsg::Status => reply(&HelperMsg::Status { jobs: helper.status() }),
            ClientMsg::Targets { mime, path } => {
                match targets_for(mime.as_deref(), path.as_ref().map(|p| p.0.as_path())) {
                    Ok(targets) => reply(&HelperMsg::Targets { targets }),
                    Err(message) => reply(&HelperMsg::Error { message }),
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
                                    let m = HelperMsg::Error {
                                        message: format!("missed {n} events (client too slow)"),
                                    };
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
    drop(tx);
    let _ = writer.await;
}
