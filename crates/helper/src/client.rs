//! Client side of the IPC (CLI, menu, app): connect, start the helper on demand, talk NDJSON.

use crate::shared::Shared;
use interprocess::local_socket::tokio::{Stream, prelude::*};
use spindle_core::protocol::{ClientKind, ClientMsg, HelperMsg, PROTO_VERSION, from_line, to_line};
use std::io;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::time::Instant;

/// How long to wait for a freshly started helper (`CLAUDE.md`: queued < 300 ms cold).
/// Costs nothing when it starts (we connect as soon as it answers) and a helper that exits
/// is reported at once; only a slow start waits. 5 s was too short on loaded CI Windows
/// runners (8 parallel cold starts + antivirus scans: `every_matrix_pair`, 2026-11-30 and
/// 2026-12-15), and a first start after install on a slow laptop is no faster.
const START_TIMEOUT: Duration = Duration::from_secs(20);

pub struct Client {
    lines: Lines<BufReader<Shared>>,
    send: Shared,
}

impl Client {
    /// Connect to a running helper and say hello.
    pub async fn connect(endpoint: &Path, kind: ClientKind) -> io::Result<Client> {
        let stream = Stream::connect(crate::server::name(endpoint)?).await?;
        let shared = Shared(std::sync::Arc::new(stream));
        let (recv, send) = (shared.clone(), shared);
        let mut c = Client { lines: BufReader::new(recv).lines(), send };
        c.send(&ClientMsg::Hello { proto: PROTO_VERSION, client: kind }).await?;
        Ok(c)
    }

    /// Connect, starting `<exe> --helper --socket <endpoint>` (detached) if nothing answers.
    pub async fn connect_or_start(endpoint: &Path, exe: &Path, kind: ClientKind) -> io::Result<Client> {
        Self::connect_or_start_with(endpoint, exe, kind, |_| {}).await
    }

    /// Same, with a hook to adjust the helper's command (tests set its environment).
    pub async fn connect_or_start_with(
        endpoint: &Path,
        exe: &Path,
        kind: ClientKind,
        configure: impl FnOnce(&mut std::process::Command),
    ) -> io::Result<Client> {
        if let Ok(c) = Self::connect(endpoint, kind).await {
            return Ok(c);
        }
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("--helper").arg("--socket").arg(endpoint);
        spindle_platform::detach(&mut cmd);
        configure(&mut cmd);
        let mut child = cmd.spawn()?;
        let result = Self::wait_started(endpoint, kind, &mut child).await;
        // Reap it whenever it exits: a long-lived client (the app) would otherwise keep a
        // zombie per helper that crashed or idled out while it was open.
        std::thread::spawn(move || child.wait());
        result
    }

    async fn wait_started(
        endpoint: &Path,
        kind: ClientKind,
        child: &mut std::process::Child,
    ) -> io::Result<Client> {
        let deadline = Instant::now() + START_TIMEOUT;
        let mut wait = Duration::from_millis(2);
        let mut lost_race = false;
        loop {
            match Self::connect(endpoint, kind).await {
                Ok(c) => return Ok(c),
                Err(e) if Instant::now() >= deadline => {
                    return Err(io::Error::new(e.kind(), format!("helper did not start: {e}")));
                }
                Err(e) => {
                    // Exit 0 = another client's helper won the race (keep connecting to it);
                    // anything else = it can't start (bad socket path, ...): say so now.
                    if !lost_race && let Ok(Some(status)) = child.try_wait() {
                        if !status.success() {
                            return Err(io::Error::new(
                                e.kind(),
                                format!("helper exited ({status}) at {}: {e}", endpoint.display()),
                            ));
                        }
                        lost_race = true;
                    }
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(Duration::from_millis(25));
                }
            }
        }
    }

    /// Connect without the handshake (diagnostics and protocol tests).
    pub async fn connect_raw(endpoint: &Path) -> io::Result<Client> {
        let stream = Stream::connect(crate::server::name(endpoint)?).await?;
        let shared = Shared(std::sync::Arc::new(stream));
        Ok(Client { lines: BufReader::new(shared.clone()).lines(), send: shared })
    }

    /// Send a raw line (diagnostics and protocol tests).
    pub async fn send_raw(&mut self, line: &str) -> io::Result<()> {
        self.send.write_all(format!("{line}\n").as_bytes()).await
    }

    /// Send raw bytes, no newline added (protocol tests).
    pub async fn send_raw_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.send.write_all(bytes).await
    }

    pub async fn send(&mut self, msg: &ClientMsg) -> io::Result<()> {
        self.send.write_all(to_line(msg).as_bytes()).await
    }

    /// Next message; `None` when the helper closed the connection.
    pub async fn recv(&mut self) -> io::Result<Option<HelperMsg>> {
        match self.lines.next_line().await? {
            Some(l) => from_line(&l).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            None => Ok(None),
        }
    }
}
