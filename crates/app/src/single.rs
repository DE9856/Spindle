//! Single instance: the first app process listens on `platform::app_endpoint()`; a later
//! launch sends its paths there (one NDJSON line `{"open":[...]}`) and exits, and the first
//! window adds them and comes to the front.

use interprocess::local_socket::{GenericFilePath, Listener, ListenerOptions, Stream, ToFsName, prelude::*};
use serde::{Deserialize, Serialize};
use spindle_core::protocol::WirePath;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

pub(crate) enum Claim {
    First(Listener),
    Forwarded,
}

#[derive(Serialize, Deserialize)]
struct Open {
    open: Vec<WirePath>,
}

fn name(endpoint: &Path) -> io::Result<interprocess::local_socket::Name<'static>> {
    spindle_platform::ipc_name(endpoint).to_fs_name::<GenericFilePath>()
}

/// Become the app instance, or forward `paths` to the running one.
pub(crate) fn claim(paths: &[PathBuf]) -> io::Result<Claim> {
    let endpoint = spindle_platform::app_endpoint()?;
    // Two launches at once: one binds, the other's bind fails and its retry connects.
    for _ in 0..3 {
        if forward(&endpoint, paths).is_ok() {
            return Ok(Claim::Forwarded);
        }
        match ListenerOptions::new().name(name(&endpoint)?).create_sync() {
            Ok(l) => return Ok(Claim::First(l)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse && !cfg!(windows) => {
                // Nobody answered (checked above): a socket file left by a crashed app.
                if forward(&endpoint, paths).is_ok() {
                    return Ok(Claim::Forwarded);
                }
                return ListenerOptions::new()
                    .name(name(&endpoint)?)
                    .try_overwrite(true)
                    .create_sync()
                    .map(Claim::First);
            }
            Err(e) if e.kind() == io::ErrorKind::AddrInUse || e.kind() == io::ErrorKind::PermissionDenied => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("another Spindle window holds the app endpoint but doesn't answer"))
}

/// Send `paths` and wait for the `ok` line, so a dead socket isn't mistaken for a live app.
fn forward(endpoint: &Path, paths: &[PathBuf]) -> io::Result<()> {
    let stream = Stream::connect(name(endpoint)?)?;
    let msg = Open { open: paths.iter().cloned().map(WirePath).collect() };
    let mut line = serde_json::to_string(&msg).map_err(io::Error::other)?;
    line.push('\n');
    let mut reader = BufReader::new(stream);
    reader.get_mut().write_all(line.as_bytes())?;
    let mut reply = String::new();
    reader.read_line(&mut reply)?;
    if reply.trim() == "ok" { Ok(()) } else { Err(io::Error::other("no reply from the app")) }
}

/// Accept later launches on a background thread; `on_open` runs on that thread.
pub(crate) fn serve(listener: Listener, on_open: impl Fn(Vec<PathBuf>) + Send + 'static) {
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let mut reader = BufReader::new(conn);
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Open>(&line) else { continue };
            let _ = reader.get_mut().write_all(b"ok\n");
            on_open(msg.open.into_iter().map(|p| p.0).collect());
        }
    });
}
