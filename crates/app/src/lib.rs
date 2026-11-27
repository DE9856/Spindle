//! Khepri desktop app (Slint), `CLAUDE.md` "Desktop app (Slint)". The app is just another
//! helper client: no parsing or file writing here (Hard rules), only `settings.json` later.
//! Phase 5 step 1: window skeleton + spikes (file drop, picker, theme, single instance).

pub mod client;
pub mod jobs;
mod single;

use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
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

    // Connect to the helper (starting it if needed) and keep the job list live.
    JOBS.with(|j| {
        let rows = Rc::new(VecModel::<JobRow>::default());
        ui.set_jobs(ModelRc::from(rows.clone()));
        *j.borrow_mut() = Some(Jobs { model: jobs::JobModel::default(), rows });
    });
    let weak = ui.as_weak();
    let _helper = client::spawn(client::connect_helper, move |event| {
        let _ = weak.upgrade_in_event_loop(move |ui| on_helper_event(&ui, event));
    })?;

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

/// The job list, owned by the UI thread (Slint models aren't `Send`).
struct Jobs {
    model: jobs::JobModel,
    rows: Rc<VecModel<JobRow>>,
}

thread_local! {
    static JOBS: RefCell<Option<Jobs>> = const { RefCell::new(None) };
}

fn on_helper_event(ui: &AppWindow, event: client::Event) {
    JOBS.with(|j| {
        let mut j = j.borrow_mut();
        let Some(Jobs { model, rows }) = j.as_mut() else { return };
        let changes = match event {
            client::Event::Connected => {
                ui.set_helper_status(SharedString::new());
                return;
            }
            client::Event::Disconnected(why) => {
                ui.set_helper_status(
                    format!("Khepri's background helper stopped ({why}). Restarting it…").into(),
                );
                model.helper_lost()
            }
            client::Event::Msg(m) => model.apply(m),
        };
        for c in changes {
            match c {
                jobs::Change::Added(i) | jobs::Change::Updated(i) => {
                    let row = job_row(&model.jobs()[i]);
                    if i < rows.row_count() {
                        rows.set_row_data(i, row);
                    } else {
                        rows.push(row);
                    }
                }
                jobs::Change::Error(e) => ui.set_helper_status(e.into()),
            }
        }
    });
}

fn job_row(job: &jobs::Job) -> JobRow {
    use khepri_core::protocol::JobState;
    let name = match job.input.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None if job.input.as_os_str().is_empty() => "…".to_owned(),
        None => job.input.to_string_lossy().into_owned(),
    };
    let progress = match job.state {
        JobState::Running | JobState::Finalizing => job.percent.map_or(-1.0, |p| (p / 100.0).clamp(0.0, 1.0)),
        _ => -1.0,
    };
    JobRow {
        name: name.into(),
        target: job.target.as_deref().unwrap_or_default().to_uppercase().into(),
        summary: jobs::summary(job).into(),
        progress,
        failed: job.state == JobState::Failed,
    }
}

/// Linux: winit over X11 (XWayland under GNOME) unless `KHEPRI_APP_WAYLAND=1`, because only
/// winit's X11 backend reports dropped files; XIM is off there (see below). Elsewhere the default.
fn select_backend() -> Result<(), slint::PlatformError> {
    let selector = slint::BackendSelector::new().backend_name("winit".into());
    #[cfg(all(unix, not(target_vendor = "apple")))]
    let selector =
        if std::env::var_os("KHEPRI_APP_WAYLAND").is_none() && std::env::var_os("DISPLAY").is_some() {
            use winit::platform::x11::EventLoopBuilderExtX11;
            // winit always gives an X11 window an XIM input context, even with IME off, and
            // IBus (`ibus-x11`) then draws an empty, see-through preedit box over the window.
            // No text field needs IME yet, so XIM stays off unless `KHEPRI_APP_IME=1`.
            if std::env::var_os("KHEPRI_APP_IME").is_none() {
                // SAFETY: called from `run` before the event loop, the IPC thread or the
                // single-instance thread exist: no other thread reads the environment.
                unsafe { std::env::set_var("XMODIFIERS", "@im=none") };
            }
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
