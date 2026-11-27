//! Khepri desktop app (Slint), `CLAUDE.md` "Desktop app (Slint)". The app is just another
//! helper client: no parsing or file writing here (Hard rules), only `settings.json` later.
//! Phase 5 step 1: window skeleton + spikes (file drop, picker, theme, single instance).

mod single;

use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::path::{Path, PathBuf};
use std::rc::Rc;

slint::include_modules!();

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("can't open a window: {0}")]
    Platform(#[from] slint::PlatformError),
    #[error("single-instance endpoint: {0}")]
    Io(#[from] std::io::Error),
}

/// Open the window with `paths` added, or hand them to the window that's already open
/// (single instance: that one comes to the front and this returns at once).
pub fn run(paths: Vec<PathBuf>) -> Result<(), AppError> {
    let listener = match single::claim(&paths)? {
        single::Claim::Forwarded => return Ok(()),
        single::Claim::First(l) => l,
    };
    select_backend()?;

    let ui = AppWindow::new()?;
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    let files = Rc::new(VecModel::<FileRow>::default());
    ui.set_files(ModelRc::from(files.clone()));
    add_paths(&files, paths);

    ui.on_remove_file({
        let files = files.clone();
        move |i| {
            if let Ok(i) = usize::try_from(i)
                && i < files.row_count()
            {
                files.remove(i);
            }
        }
    });
    ui.on_clear_files({
        let files = files.clone();
        move || files.clear()
    });
    ui.on_add_files({
        let ui = ui.as_weak();
        move || pick(ui.clone(), false)
    });
    ui.on_add_folder({
        let ui = ui.as_weak();
        move || pick(ui.clone(), true)
    });

    // External drops: Slint has no API for them, so read winit's events. On Linux they only
    // arrive over X11 (`select_backend`); winit 0.30 has no Wayland drag and drop.
    ui.window().on_winit_window_event({
        let ui = ui.as_weak();
        let files = files.clone();
        move |_, event| {
            let Some(ui) = ui.upgrade() else { return slint::winit_030::EventResult::Propagate };
            match event {
                winit::event::WindowEvent::HoveredFile(_) => ui.set_drop_hover(true),
                winit::event::WindowEvent::HoveredFileCancelled => ui.set_drop_hover(false),
                winit::event::WindowEvent::DroppedFile(p) => {
                    ui.set_drop_hover(false);
                    ui.set_page(0);
                    add_paths(&files, [p.clone()]);
                }
                _ => {}
            }
            slint::winit_030::EventResult::Propagate
        }
    });

    single::serve(listener, {
        let ui = ui.as_weak();
        move |paths| {
            let _ = ui.upgrade_in_event_loop(move |ui| {
                ui.set_page(0);
                if let Some(files) = ui.get_files().as_any().downcast_ref::<VecModel<FileRow>>() {
                    add_paths(files, paths);
                }
                raise(&ui);
            });
        }
    });

    ui.run()?;
    Ok(())
}

/// Linux: winit over X11 (XWayland under GNOME) unless `KHEPRI_APP_WAYLAND=1`, because only
/// winit's X11 backend reports dropped files. Elsewhere the default.
fn select_backend() -> Result<(), slint::PlatformError> {
    let selector = slint::BackendSelector::new().backend_name("winit".into());
    #[cfg(all(unix, not(target_vendor = "apple")))]
    let selector =
        if std::env::var_os("KHEPRI_APP_WAYLAND").is_none() && std::env::var_os("DISPLAY").is_some() {
            use winit::platform::x11::EventLoopBuilderExtX11;
            let mut builder = winit::event_loop::EventLoop::<slint::winit_030::SlintEvent>::with_user_event();
            builder.with_x11();
            selector.with_winit_event_loop_builder(builder)
        } else {
            selector
        };
    selector.select()
}

/// Bring the window to the front for a second launch. Window managers may only flash it
/// (focus-stealing prevention); that's fine.
fn raise(ui: &AppWindow) {
    let _ = ui.show();
    ui.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
    });
}

/// The native picker (`rfd`: xdg-desktop-portal on Linux, IFileOpenDialog on Windows) on its
/// own thread so the window keeps repainting; results come back through the event loop.
fn pick(ui: slint::Weak<AppWindow>, folders: bool) {
    std::thread::spawn(move || {
        let dialog = rfd::FileDialog::new();
        let picked = if folders {
            dialog.set_title("Add folders").pick_folders()
        } else {
            dialog.set_title("Add files").pick_files()
        };
        let Some(paths) = picked.filter(|p| !p.is_empty()) else { return };
        let _ = ui.upgrade_in_event_loop(move |ui| {
            if let Some(files) = ui.get_files().as_any().downcast_ref::<VecModel<FileRow>>() {
                add_paths(files, paths);
            }
        });
    });
}

/// Add paths not already listed (same path twice = once).
fn add_paths(files: &VecModel<FileRow>, paths: impl IntoIterator<Item = PathBuf>) {
    for p in paths {
        let path = display(&p);
        if files.iter().any(|r| r.path == path) {
            continue;
        }
        let name =
            p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string());
        files.push(FileRow { name: name.into(), path });
    }
}

/// For display only: the real `PathBuf` is kept separately from step 3 (paths stay
/// `OsString` end to end; this lossy string never goes back to the helper).
fn display(p: &Path) -> SharedString {
    p.to_string_lossy().as_ref().into()
}
