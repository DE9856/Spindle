//! Desktop notifications (`CLAUDE.md` Output + files). Linux: the freedesktop Notifications
//! D-Bus service (GNOME Shell) via notify-rust; "Open folder" asks the file manager over D-Bus
//! (`org.freedesktop.FileManager1.ShowItems`) to open the folder with the outputs selected.
//! No process is started. Windows: a toast (WinRT, via notify-rust); "Open folder" calls
//! `SHOpenFolderAndSelectItems`. Toasts use PowerShell's app ID until the MSI installs a Start
//! menu shortcut with Spindle's own AUMID (phase 7), so they are labelled "Windows PowerShell".

use spindle_core::notice::Notice;

/// Show `n` without blocking the caller. Errors (no session bus, no notification service)
/// are ignored: a notification is never worth failing a job over.
pub fn notify(n: Notice) {
    #[cfg(target_os = "linux")]
    {
        // The thread waits for a click until the notification is closed or the helper exits.
        let _ = std::thread::Builder::new().name("notify".into()).spawn(move || linux::show(&n));
    }
    #[cfg(windows)]
    {
        let _ = std::thread::Builder::new().name("notify".into()).spawn(move || windows::show(&n));
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = n;
}

/// Show `n` and return once it was sent, without waiting for clicks (for a process that is
/// about to exit).
pub fn notify_now(n: &Notice) {
    #[cfg(target_os = "linux")]
    linux::send(n);
    #[cfg(windows)]
    windows::send(n);
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = n;
}

/// Open the file manager with `paths` selected: Explorer (`SHOpenFolderAndSelectItems`, at
/// most 3 folders) or the FileManager1 D-Bus service (GNOME Files). No process is started.
/// Blocks briefly: call it off a UI thread.
pub fn reveal(paths: &[std::path::PathBuf]) {
    #[cfg(windows)]
    windows::reveal(&paths.iter().map(|p| p.as_path()).collect::<Vec<_>>());
    #[cfg(target_os = "linux")]
    linux::show_items(&paths.iter().map(|p| linux::file_uri(p)).collect::<Vec<_>>());
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = paths;
}

/// Open `path` with its default app, or a folder in the file manager: `ShellExecuteW`
/// ("open") on Windows; on Linux the desktop portal's `OpenFile` (files) or FileManager1
/// `ShowFolders` (folders), over D-Bus, so no process is started here. Callers only pass
/// outputs Spindle made (never an extracted file: that could be a program). Blocks briefly:
/// call it off a UI thread.
pub fn open_path(path: &std::path::Path) {
    #[cfg(windows)]
    windows::open(path);
    #[cfg(target_os = "linux")]
    linux::open(path);
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = path;
}

#[cfg(windows)]
mod windows {
    use notify_rust::NotificationResponse;
    use spindle_core::notice::Notice;
    use std::collections::BTreeMap;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    /// At most this many Explorer windows for one click (outputs in several folders).
    const MAX_FOLDERS: usize = 3;

    fn build(n: &Notice, actions: bool) -> notify_rust::Notification {
        let mut x = notify_rust::Notification::new();
        x.appname("Spindle").summary(&n.summary).body(&n.body);
        if actions && !n.reveal.is_empty() {
            x.action("open", if n.error { "Show file" } else { "Open folder" });
        }
        x
    }

    pub(super) fn send(n: &Notice) {
        let _ = build(n, false).show();
    }

    /// Show, then wait for a click on the toast (body = `Default`) or its button. Activation
    /// events only reach a live process: after the helper exits a click just closes the toast.
    pub(super) fn show(n: &Notice) {
        let Ok(handle) = build(n, true).show() else { return };
        if n.reveal.is_empty() {
            return;
        }
        let _ = handle.wait_for_response(|r: &NotificationResponse| {
            if matches!(r, NotificationResponse::Default)
                || matches!(r, NotificationResponse::Action(a) if a == "open")
            {
                let paths: Vec<&Path> = n.reveal.iter().map(|p| p.0.as_path()).collect();
                reveal(&paths);
            }
        });
    }

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    pub(super) fn open(path: &Path) {
        use windows_sys::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
        };
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        const SW_SHOWNORMAL: i32 = 1;
        let verb: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: this thread is ours; balanced below. ShellExecute wants COM initialised.
        let com = unsafe {
            CoInitializeEx(std::ptr::null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32)
        } >= 0;
        // SAFETY: NUL-terminated wide strings; no parent window.
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                wide(path).as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if com {
            // SAFETY: matches the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }

    /// Open each folder in Explorer with its items selected.
    pub(super) fn reveal(paths: &[&Path]) {
        use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
        use windows_sys::Win32::UI::Shell::{
            ILCreateFromPathW, ILFindLastID, ILFree, SHOpenFolderAndSelectItems,
        };

        let mut by_dir: BTreeMap<&Path, Vec<&Path>> = BTreeMap::new();
        for p in paths {
            if let Some(dir) = p.parent() {
                by_dir.entry(dir).or_default().push(p);
            }
        }
        // SAFETY: this thread is ours; balanced by CoUninitialize below when it succeeded.
        let com = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) } >= 0;
        for (dir, items) in by_dir.into_iter().take(MAX_FOLDERS) {
            // SAFETY: NUL-terminated wide paths; every non-NULL PIDL is freed with ILFree.
            unsafe {
                let folder = ILCreateFromPathW(wide(dir).as_ptr());
                if folder.is_null() {
                    continue;
                }
                let full: Vec<_> = items
                    .iter()
                    .map(|p| ILCreateFromPathW(wide(p).as_ptr()))
                    .filter(|i| !i.is_null())
                    .collect();
                // Children are relative to `folder`: the last ID of each absolute PIDL.
                let children: Vec<*const _> = full.iter().map(|&i| ILFindLastID(i) as *const _).collect();
                SHOpenFolderAndSelectItems(folder, children.len() as u32, children.as_ptr(), 0);
                for i in full {
                    ILFree(i);
                }
                ILFree(folder);
            }
        }
        if com {
            // SAFETY: matches the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use spindle_core::notice::Notice;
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
        x.appname("Spindle").summary(&n.summary).body(&escape(&n.body)).icon(if n.error {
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

    pub(super) fn open(path: &Path) {
        let _ = zbus::block_on(async {
            let c = zbus::Connection::session().await?;
            let reply = if path.is_dir() {
                c.call_method(
                    Some("org.freedesktop.FileManager1"),
                    "/org/freedesktop/FileManager1",
                    Some("org.freedesktop.FileManager1"),
                    "ShowFolders",
                    &(vec![file_uri(path)], ""),
                )
                .await
            } else {
                // Files go to the portal's `OpenFile` as a descriptor: its `OpenURI` answers
                // `file://` URIs with response 2 (checked on Fedora 44, xdg-desktop-portal
                // 1.22). O_PATH: nothing is read here, the portal only resolves the path.
                use std::os::fd::AsFd;
                use std::os::unix::fs::OpenOptionsExt;
                let file = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_PATH).open(path)?;
                let options = std::collections::HashMap::<&str, zbus::Variant<'_>>::new();
                c.call_method(
                    Some("org.freedesktop.portal.Desktop"),
                    "/org/freedesktop/portal/desktop",
                    Some("org.freedesktop.portal.OpenURI"),
                    "OpenFile",
                    &("", zbus::Fd::from(file.as_fd()), options),
                )
                .await
            };
            reply.map(drop)
        });
    }

    pub(super) fn show_items(uris: &[String]) {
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
