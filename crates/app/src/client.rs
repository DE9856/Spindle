//! The app's connection to the helper (`hello{client:app}`): one thread with its own small
//! tokio runtime. It subscribes to every job event, asks for `status` on each (re)connect,
//! forwards events to the UI, and sends the UI's commands. If the helper goes away it
//! reports that and reconnects, starting a new helper (with backoff). While connected the
//! subscription keeps the helper from idle exit (`CLAUDE.md`: stays alive while app open).

use spindle_core::protocol::{ClientMsg, HelperMsg, JobId, JobSpec};
use spindle_helper::client::Client;
use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// (Re)connected, subscribed, `status` requested.
    Connected,
    /// The helper went away (or couldn't be started); reconnecting. Sent once per outage.
    Disconnected(String),
    Msg(HelperMsg),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// `tag` comes back in the direct `accepted` reply (`JobModel::note_request`).
    Enqueue {
        tag: String,
        jobs: Vec<JobSpec>,
    },
    Cancel {
        job_id: Option<JobId>,
        all: bool,
    },
    /// History screen: the helper deletes finished jobs (it's the only DB writer).
    ClearHistory,
    /// Settings saved: the helper re-reads them.
    ReloadSettings,
    /// The window gained or lost focus (the app's jobs don't notify while it has focus).
    AppFocus(bool),
}

impl Command {
    fn msg(self) -> ClientMsg {
        match self {
            Command::Enqueue { tag, jobs } => ClientMsg::Enqueue { jobs, tag: Some(tag) },
            Command::Cancel { job_id, all } => ClientMsg::Cancel { job_id, all },
            Command::ClearHistory => ClientMsg::ClearHistory,
            Command::ReloadSettings => ClientMsg::ReloadSettings,
            Command::AppFocus(focused) => ClientMsg::AppFocus { focused },
        }
    }
}

/// Sends commands to the connection thread; dropping it closes the connection.
#[derive(Clone)]
pub struct Handle {
    tx: mpsc::UnboundedSender<Command>,
}

impl Handle {
    /// Queue a command; sent as soon as the helper is connected. `false` once the thread ended.
    pub fn send(&self, cmd: Command) -> bool {
        self.tx.send(cmd).is_ok()
    }
}

const BACKOFF_MIN: Duration = Duration::from_millis(100);
const BACKOFF_MAX: Duration = Duration::from_secs(5);

/// Start the connection thread. `connect` opens one connection (production: start the
/// helper if needed); `on_event` runs on that thread.
pub fn spawn<C, F>(connect: C, on_event: impl Fn(Event) + Send + 'static) -> io::Result<Handle>
where
    C: FnMut() -> F + Send + 'static,
    F: Future<Output = io::Result<Client>>,
{
    let (tx, rx) = mpsc::unbounded_channel();
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    std::thread::Builder::new()
        .name("spindle-app-ipc".into())
        .spawn(move || rt.block_on(run(connect, rx, on_event)))?;
    Ok(Handle { tx })
}

/// The production connection: this binary's helper on the usual endpoint.
pub async fn connect_helper() -> io::Result<Client> {
    let endpoint = spindle_platform::ipc_endpoint()?;
    let exe = spindle_platform::own_exe()?;
    Client::connect_or_start(&endpoint, &exe, spindle_core::protocol::ClientKind::App).await
}

async fn run<C, F>(mut connect: C, mut rx: mpsc::UnboundedReceiver<Command>, on_event: impl Fn(Event))
where
    C: FnMut() -> F,
    F: Future<Output = io::Result<Client>>,
{
    // Commands that couldn't be written yet (no connection, or the write failed).
    let mut pending: VecDeque<Command> = VecDeque::new();
    let mut backoff = BACKOFF_MIN;
    let mut reported_down = false;
    loop {
        let mut client = match connect().await {
            Ok(c) => c,
            Err(e) => {
                if !reported_down {
                    on_event(Event::Disconnected(e.to_string()));
                    reported_down = true;
                }
                // Keep taking commands while waiting; stop when the app is gone.
                let sleep = tokio::time::sleep(backoff);
                tokio::pin!(sleep);
                loop {
                    tokio::select! {
                        _ = &mut sleep => break,
                        cmd = rx.recv() => match cmd {
                            Some(c) => pending.push_back(c),
                            None => return,
                        },
                    }
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
        };
        // Subscribe before anything else so no event of a later enqueue is missed; then
        // `status` for jobs already there (other clients', or ours if only the link broke).
        if client.send(&ClientMsg::Subscribe).await.is_err() || client.send(&ClientMsg::Status).await.is_err()
        {
            continue;
        }
        backoff = BACKOFF_MIN;
        on_event(Event::Connected);
        let mut broken = false;
        while let Some(cmd) = pending.pop_front() {
            if client.send(&cmd.clone().msg()).await.is_err() {
                pending.push_front(cmd);
                broken = true;
                break;
            }
        }
        while !broken {
            tokio::select! {
                msg = client.recv() => match msg {
                    Ok(Some(m)) => on_event(Event::Msg(m)),
                    // Closed, or a line we can't read: either way this connection is done.
                    Ok(None) | Err(_) => broken = true,
                },
                cmd = rx.recv() => match cmd {
                    None => return, // app closed: dropping the client ends the subscription
                    Some(c) => {
                        if client.send(&c.clone().msg()).await.is_err() {
                            pending.push_back(c);
                            broken = true;
                        }
                    }
                },
            }
        }
        on_event(Event::Disconnected("the helper stopped".into()));
        reported_down = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use interprocess::local_socket::tokio::{Listener, Stream, prelude::*};
    use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
    use spindle_core::protocol::{ClientKind, JobState, from_line, to_line};
    use std::path::{Path, PathBuf};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn name(p: &Path) -> interprocess::local_socket::Name<'static> {
        spindle_platform::ipc_name(p).to_fs_name::<GenericFilePath>().unwrap()
    }

    fn listen(p: &Path) -> Listener {
        ListenerOptions::new().name(name(p)).try_overwrite(true).create_tokio().unwrap()
    }

    /// One fake-helper connection: lines in, lines out.
    struct Peer {
        lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<Stream>>>,
        out: tokio::io::WriteHalf<Stream>,
    }

    impl Peer {
        async fn accept(l: &Listener) -> Peer {
            let s = tokio::time::timeout(Duration::from_secs(5), l.accept()).await.unwrap().unwrap();
            let (r, w) = tokio::io::split(s);
            Peer { lines: BufReader::new(r).lines(), out: w }
        }
        async fn recv(&mut self) -> ClientMsg {
            let l =
                tokio::time::timeout(Duration::from_secs(5), self.lines.next_line()).await.unwrap().unwrap();
            from_line(&l.expect("client closed")).unwrap()
        }
        async fn send(&mut self, m: &HelperMsg) {
            self.out.write_all(to_line(m).as_bytes()).await.unwrap();
        }
        /// The handshake every connection starts with.
        async fn handshake(&mut self) {
            assert_eq!(self.recv().await, ClientMsg::Hello { proto: 1, client: ClientKind::App });
            assert_eq!(self.recv().await, ClientMsg::Subscribe);
            assert_eq!(self.recv().await, ClientMsg::Status);
        }
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<Event>) -> Event {
        tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap()
    }

    fn short_socket(dir: &tempfile::TempDir) -> PathBuf {
        dir.path().join("h.sock")
    }

    #[tokio::test]
    async fn forwards_events_sends_commands_and_reconnects() {
        let dir = tempfile::tempdir().unwrap();
        let sock = short_socket(&dir);
        let listener = listen(&sock);
        let (ev_tx, mut events) = mpsc::unbounded_channel();
        let ep = sock.clone();
        let handle = spawn(
            move || {
                let ep = ep.clone();
                async move { Client::connect(&ep, ClientKind::App).await }
            },
            move |e| {
                let _ = ev_tx.send(e);
            },
        )
        .unwrap();

        let mut peer = Peer::accept(&listener).await;
        peer.handshake().await;
        assert_eq!(next(&mut events).await, Event::Connected);

        let id = JobId::new();
        let p = HelperMsg::Progress {
            job_id: id,
            state: JobState::Running,
            percent: Some(5.0),
            speed: None,
            eta_s: None,
        };
        peer.send(&p).await;
        assert_eq!(next(&mut events).await, Event::Msg(p));

        assert!(handle.send(Command::Cancel { job_id: Some(id), all: false }));
        assert_eq!(peer.recv().await, ClientMsg::Cancel { job_id: Some(id), all: false });

        // The helper dies: one Disconnected, and a command sent meanwhile waits.
        // Listener first: dropping the peer first let a quick reconnect reach the listener
        // still open (Connected + a second Disconnected; flaked in CI 2026-12-09).
        drop(listener);
        drop(peer);
        assert!(matches!(next(&mut events).await, Event::Disconnected(_)));
        handle.send(Command::Enqueue { tag: "t1".into(), jobs: vec![] });
        tokio::time::sleep(Duration::from_millis(350)).await; // a few failed attempts
        assert!(events.try_recv().is_err(), "an outage is reported once");

        // A new helper: the app reconnects by itself, resubscribes, then sends what waited.
        let listener = listen(&sock);
        let mut peer = Peer::accept(&listener).await;
        peer.handshake().await;
        assert_eq!(next(&mut events).await, Event::Connected);
        assert_eq!(peer.recv().await, ClientMsg::Enqueue { jobs: vec![], tag: Some("t1".into()) });

        // Closing the app closes the connection.
        drop(handle);
        let end = tokio::time::timeout(Duration::from_secs(5), peer.lines.next_line()).await.unwrap();
        assert!(matches!(end, Ok(None) | Err(_)));
    }
}
