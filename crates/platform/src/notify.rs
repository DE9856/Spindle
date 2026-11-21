//! Desktop notifications (`CLAUDE.md` Output + files). Linux: the freedesktop Notifications
//! D-Bus service (GNOME Shell) via notify-rust; "Open folder" asks the file manager over D-Bus
//! (`org.freedesktop.FileManager1.ShowItems`) to open the folder with the outputs selected.
//! No process is started. Windows: step 11 (no-op until then).

use khepri_core::notice::Notice;

/// Show `n` without blocking the caller. Errors (no session bus, no notification service)
/// are ignored: a notification is never worth failing a job over.
pub fn notify(n: Notice) {
    #[cfg(target_os = "linux")]
    {
        // The thread waits for a click until the notification is closed or the helper exits.
        let _ = std::thread::Builder::new().name("notify".into()).spawn(move || linux::show(&n));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = n;
}

/// Show `n` and return once it was sent, without waiting for clicks (for a process that is
/// about to exit).
pub fn notify_now(n: &Notice) {
    #[cfg(target_os = "linux")]
    linux::send(n);
    #[cfg(not(target_os = "linux"))]
    let _ = n;
}

#[cfg(target_os = "linux")]
mod linux {
    use khepri_core::notice::Notice;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    /// Notification bodies may contain markup on GNOME: names must not be read as tags.
    fn escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }

    /// `file://` URI with every byte outside the unreserved set percent-encoded (lossless for
    /// non-UTF-8 names).
    pub(super) fn file_uri(p: &Path) -> String {
        let mut uri = String::from("file://");
        for &b in p.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                uri.push(b as char);
            } else {
                uri.push_str(&format!("%{b:02X}"));
            }
        }
        uri
    }

    pub(super) fn send(n: &Notice) {
        let _ = build(n, false).show();
    }

    fn build(n: &Notice, actions: bool) -> notify_rust::Notification {
        let mut x = notify_rust::Notification::new();
        x.appname("Khepri").summary(&n.summary).body(&escape(&n.body)).icon(if n.error {
            "dialog-error"
        } else {
            "emblem-default"
        });
        if actions && !n.reveal.is_empty() {
            // "default" = clicking the notification itself.
            x.action("default", "Open folder")
                .action("open", if n.error { "Show file" } else { "Open folder" });
        }
        x
    }

    pub(super) fn show(n: &Notice) {
        let Ok(handle) = build(n, true).show() else { return };
        if n.reveal.is_empty() {
            return;
        }
        handle.wait_for_action(|action| {
            if action == "default" || action == "open" {
                let uris: Vec<String> = n.reveal.iter().map(|p| file_uri(&p.0)).collect();
                show_items(&uris);
            }
        });
    }

    fn show_items(uris: &[String]) {
        let _ = zbus::block_on(async {
            let c = zbus::Connection::session().await?;
            c.call_method(
                Some("org.freedesktop.FileManager1"),
                "/org/freedesktop/FileManager1",
                Some("org.freedesktop.FileManager1"),
                "ShowItems",
                &(uris, ""),
            )
            .await
            .map(drop)
        });
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    #[test]
    fn uris_are_percent_encoded() {
        assert_eq!(super::linux::file_uri(Path::new("/a b/ü#.png")), "file:///a%20b/%C3%BC%23.png");
        let raw = Path::new(OsStr::from_bytes(b"/x/\xff.jpg"));
        assert_eq!(super::linux::file_uri(raw), "file:///x/%FF.jpg");
    }
}
