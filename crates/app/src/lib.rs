//! Spindle desktop app (Slint), `CLAUDE.md` "Desktop app (Slint)". The app is just another
//! helper client: no parsing or file writing here (Hard rules), only `settings.json` later.

pub mod about;
pub mod client;
pub mod convert;
pub mod history;
pub mod jobs;
pub mod settings;
mod single;

use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use spindle_core::protocol::{HelperMsg, JobId, JobSpec, Op, Refusal};
use spindle_core::settings::Quality;
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;

slint::include_modules!();

#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("can't open a window: {0}")]
    Platform(#[from] slint::PlatformError),
    #[error("single-instance endpoint: {0}")]
    Io(#[from] std::io::Error),
}

/// What the `spindle` binary gives the app (it links the engines; this crate doesn't).
#[derive(Clone, Copy)]
pub struct Host {
    /// The conversion targets this build produces.
    pub offer: convert::Offer,
    /// `spindle targets --dump` (the menu toggle writes it for the GNOME extension).
    pub targets_dump: fn() -> String,
    /// Linked libraries and their versions (About).
    pub libraries: fn() -> Vec<spindle_core::versions::Library>,
}

/// Open the window with `paths` added, or hand them to the window that's already open
/// (single instance: that one comes to the front and this returns at once).
pub fn run(paths: Vec<PathBuf>, host: Host) -> Result<(), AppError> {
    let listener = match single::claim(&paths)? {
        single::Claim::Forwarded => return Ok(()),
        single::Claim::First(l) => l,
    };
    select_backend()?;

    let ui = AppWindow::new()?;
    let dirs = Dirs { config: spindle_platform::config_dir(), state: spindle_platform::state_dir() };
    setup(&ui, host, dirs, paths, client::connect_helper)?;
    window_events(&ui);

    single::serve(listener, {
        let ui = ui.as_weak();
        move |paths| {
            let _ = ui.upgrade_in_event_loop(move |ui| {
                ui.set_page(0);
                add_paths(&ui, paths);
                raise(&ui);
            });
        }
    });

    ui.run()?;
    // Dropping the state drops the helper handle: the connection closes (jobs keep running).
    STATE.with(|s| s.borrow_mut().take());
    Ok(())
}

/// Where the app reads settings and history: the user's folders, or a test's temp dirs.
pub struct Dirs {
    pub config: Option<PathBuf>,
    pub state: Option<PathBuf>,
}

/// Fill `ui` and wire its callbacks, with `paths` added and the helper reached through
/// `connect` (production: `client::connect_helper`; tests: a fake helper). No window events,
/// no single instance: `run` adds those.
fn setup<C, F>(
    ui: &AppWindow,
    host: Host,
    dirs: Dirs,
    paths: Vec<PathBuf>,
    connect: C,
) -> Result<(), AppError>
where
    C: FnMut() -> F + Send + 'static,
    F: std::future::Future<Output = std::io::Result<spindle_helper::client::Client>>,
{
    let Host { offer, targets_dump, libraries } = host;
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    // Settings: shown on the Settings screen; the Convert screen's preset starts at `quality`.
    let (loaded, problem) = spindle_platform::load_settings_in(dirs.config.as_deref());
    let qi = Quality::ALL.iter().position(|q| *q == loaded.quality).unwrap_or(0);
    ui.set_quality_index(i32::try_from(qi).unwrap_or(0));
    let ram = spindle_platform::total_memory();
    ui.set_settings_form(form_to_ui(&settings::form(&loaded, ram)));
    ui.set_max_memory_mb(i32::try_from(settings::max_memory_mb(ram)).unwrap_or(i32::MAX));
    ui.set_setting_qualities(strings(&settings::QUALITY_LABELS));
    ui.set_setting_output_rules(strings(&settings::OUTPUT_RULES.map(|(_, l)| l)));
    ui.set_menu_name(
        if cfg!(windows) { "the Explorer right-click menu" } else { "the Files right-click menu" }.into(),
    );
    ui.set_menu_installed(spindle_platform::menu::is_installed());
    ui.set_about_libraries(about_rows(&about::libraries(&libraries())));
    if let Some(p) = problem {
        ui.set_settings_status(format!("The settings file couldn't be read ({p}); showing defaults.").into());
    }
    let files = Rc::new(VecModel::<FileRow>::default());
    ui.set_files(ModelRc::from(files.clone()));
    let jobs = Rc::new(VecModel::<JobRow>::default());
    ui.set_jobs(ModelRc::from(jobs.clone()));
    let history_rows = Rc::new(VecModel::<HistoryRow>::default());
    ui.set_history_rows(ModelRc::from(history_rows.clone()));
    let filters: Vec<SharedString> = history::FILTERS.iter().map(|(_, l)| SharedString::from(*l)).collect();
    ui.set_history_filters(ModelRc::new(VecModel::from(filters)));

    // Connect to the helper (starting it if needed) and keep the job list live.
    let weak = ui.as_weak();
    let helper = client::spawn(connect, move |event| {
        let _ = weak.upgrade_in_event_loop(move |ui| on_helper_event(&ui, event));
    })?;
    STATE.with(|s| {
        *s.borrow_mut() = Some(State {
            list: convert::List::new(offer),
            files,
            model: jobs::JobModel::default(),
            jobs,
            helper,
            next_tag: 0,
            all_to: Vec::new(),
            confirms: VecDeque::new(),
            passwords: VecDeque::new(),
            password_sent: HashSet::new(),
            history: history::View::new(dirs.state.as_ref().map(|d| d.join("history.db"))),
            history_rows,
            history_timer: slint::Timer::default(),
            settings: loaded,
            config_dir: dirs.config,
            save_timer: slint::Timer::default(),
            focused: false,
        })
    });
    with_state(|s| {
        s.list.add(paths);
        s.refresh_files(ui);
    });

    ui.on_remove_file({
        let ui = ui.as_weak();
        move |i| edit_list(&ui, |l| l.remove(index(i)))
    });
    ui.on_clear_files({
        let ui = ui.as_weak();
        move || edit_list(&ui, convert::List::clear)
    });
    ui.on_set_choice({
        let ui = ui.as_weak();
        move |i, c| edit_row(&ui, index(i), |l| l.set_choice(index(i), index(c)))
    });
    ui.on_set_category({
        let ui = ui.as_weak();
        move |i, c| edit_row(&ui, index(i), |l| l.set_category(index(i), index(c)))
    });
    ui.on_set_recursive({
        let ui = ui.as_weak();
        move |i, on| edit_row(&ui, index(i), |l| l.set_recursive(index(i), on))
    });
    ui.on_set_all({
        let ui = ui.as_weak();
        move |t| {
            let Some(ui) = ui.upgrade() else { return };
            with_state(|s| {
                if let Some(target) = s.all_to.get(index(t)).copied() {
                    s.list.set_all(target);
                    s.refresh_files(&ui);
                }
            });
        }
    });
    ui.on_start_jobs({
        let ui = ui.as_weak();
        move || {
            if let Some(ui) = ui.upgrade() {
                with_state(|s| s.start(&ui));
            }
        }
    });
    ui.on_confirm_many({
        let ui = ui.as_weak();
        move |yes| {
            if let Some(ui) = ui.upgrade() {
                with_state(|s| s.answer_confirm(&ui, yes));
            }
        }
    });
    ui.on_password_entered({
        let ui = ui.as_weak();
        move |pw| {
            if let Some(ui) = ui.upgrade() {
                with_state(|s| s.answer_password(&ui, Some(pw.as_str())));
            }
        }
    });
    ui.on_password_cancelled({
        let ui = ui.as_weak();
        move || {
            if let Some(ui) = ui.upgrade() {
                with_state(|s| s.answer_password(&ui, None));
            }
        }
    });
    let on_ui = |ui: &AppWindow, f: fn(&mut State, &AppWindow)| {
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                with_state(|s| f(s, &ui));
            }
        }
    };
    ui.on_page_changed({
        let ui = ui.as_weak();
        move |page| {
            let Some(ui) = ui.upgrade() else { return };
            if page == HISTORY_PAGE {
                with_state(|s| s.refresh_history(&ui, true));
            } else if page == ABOUT_PAGE && ui.get_about_state() == 0 {
                load_machine_info(&ui, false);
            }
        }
    });
    ui.on_reprobe({
        let ui = ui.as_weak();
        move || {
            if let Some(ui) = ui.upgrade() {
                load_machine_info(&ui, true);
            }
        }
    });
    ui.on_history_set_filter({
        let ui = ui.as_weak();
        move |i| {
            let Some(ui) = ui.upgrade() else { return };
            with_state(|s| {
                if let Some((f, _)) = history::FILTERS.get(index(i)) {
                    s.history.set_filter(*f);
                    ui.set_history_filter(i);
                    s.refresh_history(&ui, false);
                }
            });
        }
    });
    ui.on_history_more(on_ui(ui, |s, ui| {
        if s.history.more() {
            s.refresh_history(ui, false);
        }
    }));
    ui.on_history_clear(|| {
        with_state(|s| {
            s.helper.send(client::Command::ClearHistory);
        })
    });
    ui.on_history_open(|i| with_state(|s| s.open_history(index(i), false)));
    ui.on_history_show(|i| with_state(|s| s.open_history(index(i), true)));
    ui.on_settings_changed({
        let ui = ui.as_weak();
        move || {
            if let Some(ui) = ui.upgrade() {
                with_state(|s| s.schedule_save(&ui));
            }
        }
    });
    ui.on_choose_output_folder({
        let ui = ui.as_weak();
        move || {
            let ui = ui.clone();
            std::thread::spawn(move || {
                let Some(dir) = rfd::FileDialog::new().set_title("Save results in").pick_folder() else {
                    return;
                };
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    let mut f = ui.get_settings_form();
                    f.output_folder = dir.to_string_lossy().as_ref().into();
                    ui.set_settings_form(f);
                    with_state(|s| {
                        s.settings.output_folder = Some(dir);
                        s.schedule_save(&ui);
                    });
                });
            });
        }
    });
    ui.on_set_menu({
        let ui = ui.as_weak();
        move |on| {
            let Some(w) = ui.upgrade() else { return };
            w.set_menu_busy(true);
            let ui = ui.clone();
            // Registry / file writes: off the UI thread.
            std::thread::spawn(move || {
                let result = if on {
                    spindle_platform::menu::menu_exe()
                        .and_then(|exe| spindle_platform::menu::install(&exe, &targets_dump()))
                        .map(|done| done.notes.join(" "))
                } else {
                    spindle_platform::menu::uninstall().map(|_| String::new())
                };
                let _ = ui.upgrade_in_event_loop(move |ui| {
                    ui.set_menu_busy(false);
                    ui.set_menu_installed(spindle_platform::menu::is_installed());
                    ui.set_menu_status(
                        match result {
                            Ok(notes) if on => format!("Menu added. {notes}").trim().to_owned(),
                            Ok(_) => "Menu removed.".to_owned(),
                            Err(e) => format!("Couldn't change the menu: {e}"),
                        }
                        .into(),
                    );
                });
            });
        }
    });
    ui.on_cancel_job(|i| with_state(|s| s.cancel(Some(index(i)))));
    ui.on_cancel_all(|| with_state(|s| s.cancel(None)));
    ui.on_retry_job(|i| with_state(|s| s.retry(index(i))));
    ui.on_show_job(|i| with_state(|s| s.show(index(i))));
    ui.on_clear_finished(|| with_state(State::clear_finished));
    ui.on_add_files({
        let ui = ui.as_weak();
        move || pick(ui.clone(), false)
    });
    ui.on_add_folder({
        let ui = ui.as_weak();
        move || pick(ui.clone(), true)
    });

    Ok(())
}

/// Drops, drag hover and focus: winit window events (not on the test backend).
fn window_events(ui: &AppWindow) {
    // External drops: Slint has no API for them, so read winit's events. On Linux they only
    // arrive over X11 (`select_backend`); winit 0.30 has no Wayland drag and drop.
    ui.window().on_winit_window_event({
        let ui = ui.as_weak();
        move |_, event| {
            let Some(ui) = ui.upgrade() else { return slint::winit_030::EventResult::Propagate };
            match event {
                winit::event::WindowEvent::HoveredFile(_) => ui.set_drop_hover(true),
                winit::event::WindowEvent::HoveredFileCancelled => ui.set_drop_hover(false),
                winit::event::WindowEvent::Focused(focused) => {
                    let focused = *focused;
                    with_state(|s| {
                        s.focused = focused;
                        s.helper.send(client::Command::AppFocus(focused));
                    });
                }
                winit::event::WindowEvent::DroppedFile(p) => {
                    ui.set_drop_hover(false);
                    ui.set_page(0);
                    add_paths(&ui, vec![p.clone()]);
                }
                _ => {}
            }
            slint::winit_030::EventResult::Propagate
        }
    });
}

/// Everything the UI thread owns (Slint models aren't `Send`).
struct State {
    list: convert::List,
    files: Rc<VecModel<FileRow>>,
    model: jobs::JobModel,
    jobs: Rc<VecModel<JobRow>>,
    helper: client::Handle,
    next_tag: u64,
    /// Targets behind the "All to" dropdown entries (after its prompt).
    all_to: Vec<spindle_core::Format>,
    /// Folder requests refused for too many files, waiting for the user's answer (front shown).
    confirms: VecDeque<Vec<JobSpec>>,
    /// Extractions waiting for a password (front shown).
    passwords: VecDeque<JobId>,
    /// Archives we already sent a password for: asking again means it was wrong.
    password_sent: HashSet<PathBuf>,
    history: history::View,
    history_rows: Rc<VecModel<HistoryRow>>,
    /// Coalesces History refreshes while many jobs finish.
    history_timer: slint::Timer,
    /// As loaded (fields the Settings screen doesn't show are kept on save).
    settings: spindle_core::settings::Settings,
    /// Where `settings.json` lives (`None`: nowhere to save).
    config_dir: Option<PathBuf>,
    /// Saves once the user stops changing values.
    save_timer: slint::Timer,
    /// The window has focus (told to each new helper after a reconnect).
    focused: bool,
}

/// `page` of the History and About screens (nav order in `app.slint`).
const HISTORY_PAGE: i32 = 2;
const ABOUT_PAGE: i32 = 5;

/// GPU encoders + sandbox layers, exactly as `spindle info --json` (same function): off the UI
/// thread (it starts `spindle --sandbox-check`, and `reprobe` test-encodes on every GPU).
fn load_machine_info(ui: &AppWindow, reprobe: bool) {
    ui.set_about_state(1);
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let info = spindle_platform::own_exe().map(|exe| spindle_helper::gpu::machine_info(&exe, reprobe));
        let _ = weak.upgrade_in_event_loop(move |ui| match info {
            Ok(info) => {
                ui.set_about_gpu(about_rows(&about::gpu(&info)));
                ui.set_about_sandbox(about_rows(&about::sandbox(&info)));
                ui.set_about_office(about_rows(&about::office(&info)));
                ui.set_about_state(2);
            }
            Err(e) => {
                let row = about::Row {
                    name: "Spindle".into(),
                    value: "unknown".into(),
                    detail: e.to_string(),
                    ok: Some(false),
                };
                ui.set_about_gpu(about_rows(std::slice::from_ref(&row)));
                ui.set_about_state(2);
            }
        });
    });
}

fn about_rows(rows: &[about::Row]) -> ModelRc<AboutRow> {
    let rows: Vec<AboutRow> = rows
        .iter()
        .map(|r| AboutRow {
            name: r.name.as_str().into(),
            value: r.value.as_str().into(),
            detail: r.detail.as_str().into(),
            state: match r.ok {
                None => 0,
                Some(true) => 1,
                Some(false) => 2,
            },
        })
        .collect();
    ModelRc::new(VecModel::from(rows))
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with_state(f: impl FnOnce(&mut State)) {
    STATE.with(|s| {
        if let Some(s) = s.borrow_mut().as_mut() {
            f(s);
        }
    });
}

fn index(i: i32) -> usize {
    usize::try_from(i).unwrap_or(usize::MAX)
}

/// Add/remove/clear: the row set changes, so rebuild.
fn edit_list(ui: &slint::Weak<AppWindow>, f: impl FnOnce(&mut convert::List)) {
    let Some(ui) = ui.upgrade() else { return };
    with_state(|s| {
        f(&mut s.list);
        s.refresh_files(&ui);
    });
}

/// A choice in one row: update that row (rebuilding would reset the list's scroll and the
/// open dropdown) and the "All to" list.
fn edit_row(ui: &slint::Weak<AppWindow>, i: usize, f: impl FnOnce(&mut convert::List)) {
    let Some(ui) = ui.upgrade() else { return };
    with_state(|s| {
        f(&mut s.list);
        if let Some(item) = s.list.items().get(i)
            && i < s.files.row_count()
        {
            s.files.set_row_data(i, file_row(item));
        }
        s.refresh_all_to(&ui);
    });
}

fn add_paths(ui: &AppWindow, paths: Vec<PathBuf>) {
    with_state(|s| {
        if s.list.add(paths) > 0 {
            s.refresh_files(ui);
        }
    });
}

impl State {
    fn refresh_files(&mut self, ui: &AppWindow) {
        let rows: Vec<FileRow> = self.list.items().iter().map(file_row).collect();
        self.files.set_vec(rows);
        self.refresh_all_to(ui);
    }

    fn refresh_all_to(&mut self, ui: &AppWindow) {
        self.all_to = self.list.common_targets();
        let mut labels: Vec<SharedString> = vec!["All to…".into()];
        labels.extend(self.all_to.iter().map(|t| SharedString::from(t.ext().to_ascii_uppercase())));
        if self.all_to.is_empty() {
            labels.clear();
        }
        ui.set_all_to(ModelRc::new(VecModel::from(labels)));
        ui.set_can_start(self.list.items().iter().any(convert::Item::runnable));
    }

    fn tag(&mut self) -> String {
        self.next_tag += 1;
        format!("app-{}", self.next_tag)
    }

    fn send(&mut self, jobs: Vec<JobSpec>) {
        let tag = self.tag();
        self.model.note_request(tag.clone(), jobs.clone());
        self.helper.send(client::Command::Enqueue { tag, jobs });
    }

    /// Start: send every runnable row, then clear the list (the Queue shows them now).
    fn start(&mut self, ui: &AppWindow) {
        let mut requests = self.list.requests();
        if requests.is_empty() {
            return;
        }
        let quality = Quality::ALL.get(index(ui.get_quality_index())).copied().unwrap_or_default();
        for job in requests.iter_mut().flat_map(|r| r.jobs.iter_mut()) {
            if matches!(job.op, Op::Convert | Op::Compress) {
                job.options.insert("quality".into(), quality.as_str().into());
            }
        }
        let n: usize = requests.iter().flat_map(|r| &r.jobs).map(|j| j.inputs.len()).sum();
        for r in requests {
            self.send(r.jobs);
        }
        let skipped = self.list.items().iter().filter(|i| !i.runnable()).count();
        self.list.clear();
        self.refresh_files(ui);
        let mut status = if n == 1 {
            "Added 1 item to the queue.".to_owned()
        } else {
            format!("Added {n} items to the queue.")
        };
        if skipped > 0 {
            status.push_str(&format!(" Skipped {skipped} unsupported."));
        }
        ui.set_convert_status(status.into());
    }

    /// Show the loaded history rows; `reload` reads the first page(s) again first.
    fn refresh_history(&mut self, ui: &AppWindow, reload: bool) {
        if reload {
            self.history.reload();
        }
        let now = history::now_ms();
        let rows: Vec<HistoryRow> =
            self.history.rows.iter().map(|r| history_row(&history::entry(r, now))).collect();
        self.history_rows.set_vec(rows);
        ui.set_history_has_more(self.history.has_more());
        let total = self.history.total;
        ui.set_history_summary(match total {
            0 => SharedString::new(),
            1 => "1 job".into(),
            n => format!("{n} jobs").into(),
        });
    }

    /// Jobs finished while History is open: refresh once things settle (not per job).
    fn history_changed(&self, ui: &AppWindow) {
        if ui.get_page() != HISTORY_PAGE || self.history_timer.running() {
            return;
        }
        let weak = ui.as_weak();
        self.history_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(500),
            move || {
                if let Some(ui) = weak.upgrade() {
                    with_state(|s| s.refresh_history(&ui, true));
                }
            },
        );
    }

    /// Open history row `i`'s output (only outputs `history::entry` allows), or show it in
    /// its folder; off the UI thread (COM / D-Bus).
    fn open_history(&self, i: usize, show: bool) {
        let Some(e) = self.history.rows.get(i).map(|r| history::entry(r, 0)) else { return };
        let Some(out) = e.output.filter(|_| show || e.can_open) else { return };
        std::thread::spawn(move || {
            if show {
                spindle_platform::reveal(&[out]);
            } else {
                spindle_platform::open_path(&out);
            }
        });
    }

    /// Save the Settings screen shortly after the last change (spin boxes fire per step).
    fn schedule_save(&self, ui: &AppWindow) {
        let weak = ui.as_weak();
        self.save_timer.start(
            slint::TimerMode::SingleShot,
            std::time::Duration::from_millis(400),
            move || {
                if let Some(ui) = weak.upgrade() {
                    with_state(|s| s.save_settings(&ui));
                }
            },
        );
    }

    /// Write `settings.json` (keeps unknown keys) and have the helper re-read it.
    fn save_settings(&mut self, ui: &AppWindow) {
        let mut form = form_from_ui(&ui.get_settings_form());
        if form.output_folder.is_none() {
            form.output_folder = self.settings.output_folder.clone();
        }
        let next = settings::apply(&self.settings, &form);
        let saved = match &self.config_dir {
            Some(dir) => spindle_platform::save_settings_in(dir, &next),
            None => Err(std::io::Error::other("no config folder")),
        };
        match saved {
            Ok(_) => {
                self.settings = next;
                self.helper.send(client::Command::ReloadSettings);
                ui.set_settings_status("Saved. New jobs use these settings.".into());
            }
            Err(e) => ui.set_settings_status(format!("Couldn't save the settings: {e}").into()),
        }
    }

    /// Cancel row `i`, or (`None`) everything queued or running.
    fn cancel(&mut self, i: Option<usize>) {
        let cmd = match i {
            None => client::Command::Cancel { job_id: None, all: true },
            Some(i) => match self.model.jobs().get(i).filter(|j| j.cancellable()) {
                Some(j) => client::Command::Cancel { job_id: Some(j.id), all: false },
                None => return,
            },
        };
        self.helper.send(cmd);
    }

    /// Send row `i`'s request again; the new job takes over the row.
    fn retry(&mut self, i: usize) {
        let Some(job) = self.model.jobs().get(i) else { return };
        let (id, input) = (job.id, job.input.clone());
        let tag = self.tag();
        if let Some(spec) = self.model.retry(id, tag.clone()) {
            // A fresh try: a password prompt for it isn't a "wrong password" one.
            self.password_sent.remove(&input);
            self.helper.send(client::Command::Enqueue { tag, jobs: vec![spec] });
        }
    }

    /// Open the file manager with row `i`'s output selected (off the UI thread: D-Bus/COM).
    fn show(&self, i: usize) {
        if let Some(out) = self.model.jobs().get(i).and_then(jobs::Job::shown_output) {
            let out = out.to_path_buf();
            std::thread::spawn(move || spindle_platform::reveal(&[out]));
        }
    }

    /// Drop finished rows (not one whose password is being asked for).
    fn clear_finished(&mut self) {
        let keep: Vec<JobId> = self.passwords.iter().copied().collect();
        if self.model.clear_finished(&keep) {
            self.jobs.set_vec(self.model.jobs().iter().map(job_row).collect::<Vec<_>>());
        }
    }

    fn answer_confirm(&mut self, ui: &AppWindow, yes: bool) {
        if let Some(mut jobs) = self.confirms.pop_front()
            && yes
        {
            convert::confirm_many(&mut jobs);
            self.send(jobs);
        }
        self.show_next_confirm(ui);
    }

    fn show_next_confirm(&self, ui: &AppWindow) {
        let msg = self.confirms.front().map(|jobs| confirm_text(jobs)).unwrap_or_default();
        ui.set_confirm_message(msg.into());
    }

    fn answer_password(&mut self, ui: &AppWindow, password: Option<&str>) {
        if let Some(id) = self.passwords.pop_front()
            && let Some(pw) = password
            && let Some(job) = self.model.get(id)
            && let Some(spec) = job.spec.clone()
        {
            self.password_sent.insert(job.input.clone());
            let tag = self.tag();
            self.model.note_retry(tag.clone(), spec.clone(), id);
            let jobs = vec![convert::with_password(spec, pw)];
            self.helper.send(client::Command::Enqueue { tag, jobs });
        }
        self.show_next_password(ui);
    }

    fn show_next_password(&self, ui: &AppWindow) {
        let job = self.passwords.front().and_then(|id| self.model.get(*id));
        let (msg, retry) = match job {
            Some(j) => (
                format!("“{}” is password-protected. Enter its password to extract it.", file_name(&j.input)),
                self.password_sent.contains(&j.input),
            ),
            None => (String::new(), false),
        };
        ui.set_password_message(msg.into());
        ui.set_password_retry(retry);
    }
}

fn on_helper_event(ui: &AppWindow, event: client::Event) {
    with_state(|s| {
        let changes = match event {
            client::Event::Connected => {
                ui.set_helper_status(SharedString::new());
                if s.focused {
                    s.helper.send(client::Command::AppFocus(true));
                }
                return;
            }
            client::Event::Disconnected(why) => {
                ui.set_helper_status(
                    format!("Spindle's background helper stopped ({why}). Restarting it…").into(),
                );
                s.model.helper_lost()
            }
            client::Event::Msg(m) => {
                if matches!(m, HelperMsg::Done { .. } | HelperMsg::Failed { .. }) {
                    s.history_changed(ui);
                }
                s.model.apply(m)
            }
        };
        for c in changes {
            match c {
                jobs::Change::Added(i) | jobs::Change::Updated(i) => {
                    let row = job_row(&s.model.jobs()[i]);
                    if i < s.jobs.row_count() {
                        s.jobs.set_row_data(i, row);
                    } else {
                        s.jobs.push(row);
                    }
                }
                jobs::Change::Removed(i) => {
                    if i < s.jobs.row_count() {
                        s.jobs.remove(i);
                    }
                }
                jobs::Change::Error(e) => ui.set_helper_status(e.into()),
                jobs::Change::HistoryCleared(_) => s.refresh_history(ui, true),
                jobs::Change::SettingsReloaded(Some(problem)) => {
                    ui.set_settings_status(
                        format!("Saved, but the helper couldn't read it: {problem}").into(),
                    );
                }
                jobs::Change::SettingsReloaded(None) => {}
                jobs::Change::Refused { reason: Some(Refusal::TooManyFiles), jobs, .. } => {
                    s.confirms.push_back(jobs);
                    if s.confirms.len() == 1 {
                        s.show_next_confirm(ui);
                    }
                }
                jobs::Change::Refused { message, .. } => {
                    ui.set_convert_status(sentence(&message).into());
                }
                jobs::Change::NeedsPassword(i) => {
                    let id = s.model.jobs()[i].id;
                    if !s.passwords.contains(&id) {
                        s.passwords.push_back(id);
                        if s.passwords.len() == 1 {
                            s.show_next_password(ui);
                        }
                    }
                }
            }
        }
    });
}

/// "Photos has more than 500 images to convert. Convert all of them?"
fn confirm_text(jobs: &[JobSpec]) -> String {
    let what = match jobs.first().and_then(|j| j.options.get("contents")).and_then(|v| v.as_str()) {
        Some("image") => "images",
        Some("video") => "videos",
        _ => "audio files",
    };
    let folder = jobs.first().and_then(|j| j.inputs.first()).map(|p| file_name(&p.0)).unwrap_or_default();
    format!(
        "“{folder}” has more than {} {what} to convert. Convert all of them (up to {})? They are queued one by one; you can cancel them in Queue.",
        spindle_helper::folder::MAX_FOLDER_FILES,
        spindle_helper::folder::MAX_FOLDER_FILES_CONFIRMED,
    )
}

/// The helper's one-line refusals start lower-case ("no images to convert ..."): capitalise.
fn sentence(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect::<String>() + if s.ends_with('.') { "" } else { "." },
        None => String::new(),
    }
}

fn file_name(p: &std::path::Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned())
}

fn file_row(it: &convert::Item) -> FileRow {
    let strings = |v: Vec<String>| {
        ModelRc::new(VecModel::from(v.into_iter().map(SharedString::from).collect::<Vec<_>>()))
    };
    FileRow {
        name: it.name().into(),
        // Display only: the real `PathBuf` stays in `convert::List` (paths stay `OsString`
        // end to end; this lossy string never goes back to the helper).
        path: it.path.to_string_lossy().as_ref().into(),
        kind: it.kind_label().into(),
        folder: it.is_folder(),
        choices: strings(it.choices()),
        choice: i32::try_from(it.choice).unwrap_or(0),
        categories: strings(it.categories()),
        category: i32::try_from(it.category).unwrap_or(0),
        recursive: it.recursive,
    }
}

fn strings(items: &[&str]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.iter().map(|s| SharedString::from(*s)).collect::<Vec<_>>()))
}

fn as_int(v: u32) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

fn form_to_ui(f: &settings::Form) -> SettingsForm {
    SettingsForm {
        quality: as_int(f.quality as u32),
        output: as_int(f.output as u32),
        output_folder: f
            .output_folder
            .as_deref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
            .into(),
        recursive: f.recursive,
        parallel: as_int(f.parallel),
        idle_minutes: as_int(f.idle_minutes),
        max_total_gb: as_int(f.max_total_gb),
        max_entries: as_int(f.max_entries),
        max_ratio: as_int(f.max_ratio),
        worker_mb: as_int(f.worker_mb),
        video_worker_mb: as_int(f.video_worker_mb),
    }
}

/// The screen's values. `output_folder` comes back `None`: the real (lossless) path is kept
/// in `State` (`settings.output_folder` or the one just picked), never this display string.
fn form_from_ui(f: &SettingsForm) -> settings::Form {
    let u = |v: i32| u32::try_from(v).unwrap_or(0);
    settings::Form {
        quality: u(f.quality) as usize,
        output: u(f.output) as usize,
        output_folder: None,
        recursive: f.recursive,
        parallel: u(f.parallel),
        idle_minutes: u(f.idle_minutes),
        max_total_gb: u(f.max_total_gb),
        max_entries: u(f.max_entries),
        max_ratio: u(f.max_ratio),
        worker_mb: u(f.worker_mb),
        video_worker_mb: u(f.video_worker_mb),
    }
}

fn history_row(e: &history::Entry) -> HistoryRow {
    HistoryRow {
        name: e.name.as_str().into(),
        what: e.what.as_str().into(),
        when: e.when.as_str().into(),
        outcome: e.outcome.as_str().into(),
        failed: e.failed,
        can_open: e.can_open,
        can_show: e.output.is_some(),
        tip: e.tip.as_str().into(),
    }
}

fn job_row(job: &jobs::Job) -> JobRow {
    use spindle_core::protocol::JobState;
    let name = match job.input.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        None if job.input.as_os_str().is_empty() => "…".to_owned(),
        None => job.input.to_string_lossy().into_owned(),
    };
    let progress = match job.state {
        JobState::Running | JobState::Finalizing => job.percent.map_or(-1.0, |p| (p / 100.0).clamp(0.0, 1.0)),
        _ => -1.0,
    };
    let target = match (&job.target, &job.spec) {
        (Some(t), _) => t.to_uppercase(),
        (None, Some(s)) if s.op == spindle_core::protocol::Op::Extract => "Extract".into(),
        _ => String::new(),
    };
    JobRow {
        name: name.into(),
        target: target.into(),
        summary: jobs::summary(job).into(),
        progress,
        failed: job.state == JobState::Failed,
        can_cancel: job.cancellable(),
        can_retry: job.retryable(),
        can_show: job.shown_output().is_some(),
        tip: jobs::tip([job.input.as_path()], job.shown_output()).into(),
    }
}

/// Linux: winit over X11 (XWayland under GNOME) unless `SPINDLE_APP_WAYLAND=1`, because only
/// winit's X11 backend reports dropped files; XIM is off there (see below). Elsewhere the default.
fn select_backend() -> Result<(), slint::PlatformError> {
    let selector = slint::BackendSelector::new().backend_name("winit".into());
    #[cfg(all(unix, not(target_vendor = "apple")))]
    let selector =
        if std::env::var_os("SPINDLE_APP_WAYLAND").is_none() && std::env::var_os("DISPLAY").is_some() {
            use winit::platform::x11::EventLoopBuilderExtX11;
            // winit always gives an X11 window an XIM input context, even with IME off, and
            // IBus (`ibus-x11`) then draws an empty, see-through preedit box over the window.
            // The only text field (archive password) needs no IME, so XIM stays off unless
            // `SPINDLE_APP_IME=1`.
            if std::env::var_os("SPINDLE_APP_IME").is_none() {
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
        let _ = ui.upgrade_in_event_loop(move |ui| add_paths(&ui, paths));
    });
}

/// Screen-state tests on Slint's headless testing backend: the real `AppWindow`, driven
/// through its accessible labels (what a screen reader or keyboard user reaches), a fake
/// helper that records what the app sends, and temp folders for settings and history.
#[cfg(test)]
mod screens {
    use super::*;
    use i_slint_backend_testing::{ElementHandle, init_no_event_loop, mock_elapsed_time};
    use interprocess::local_socket::tokio::prelude::*;
    use interprocess::local_socket::{GenericFilePath, ListenerOptions, ToFsName};
    use spindle_core::ErrorCode;
    use spindle_core::protocol::{ClientKind, ClientMsg, JobState, WirePath, from_line};
    use spindle_core::{Capabilities, Detected, Format};
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;
    use tokio::io::AsyncBufReadExt;

    fn offer(d: Detected) -> Vec<Format> {
        spindle_core::convert_targets(d, Capabilities::NONE)
    }

    struct Rig {
        ui: AppWindow,
        sent: Receiver<ClientMsg>,
        dir: tempfile::TempDir,
    }

    impl Rig {
        /// A window with `paths` added (names in the temp dir; folders end in `/`) and
        /// `settings` as the saved `settings.json`.
        fn new(paths: &[&str], settings: Option<&str>) -> Rig {
            init_no_event_loop();
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("config");
            std::fs::create_dir_all(&config).unwrap();
            if let Some(s) = settings {
                std::fs::write(config.join("settings.json"), s).unwrap();
            }
            let paths: Vec<PathBuf> = paths
                .iter()
                .map(|p| {
                    let path = dir.path().join(p.trim_end_matches('/'));
                    if p.ends_with('/') {
                        std::fs::create_dir_all(&path).unwrap();
                    } else {
                        std::fs::write(&path, b"x").unwrap();
                    }
                    path
                })
                .collect();
            let sock = dir.path().join("h.sock");
            let sent = fake_helper(&sock);
            let ui = AppWindow::new().unwrap();
            let host = Host { offer, targets_dump: String::new, libraries: Vec::new };
            let dirs = Dirs { config: Some(config), state: Some(dir.path().join("state")) };
            setup(&ui, host, dirs, paths, move || {
                let sock = sock.clone();
                async move { spindle_helper::client::Client::connect(&sock, ClientKind::App).await }
            })
            .unwrap();
            // Shown, so `if`/`for` branches and list rows exist (they're built lazily).
            ui.show().unwrap();
            Rig { ui, sent, dir }
        }

        /// Activate the control with this accessible label, as a screen reader would.
        fn press(&self, label: &str) {
            // A control's own caption is a Text with the same label: skip text.
            let found: Vec<_> = ElementHandle::find_by_accessible_label(&self.ui, label)
                .filter(|e| e.accessible_role() != Some(i_slint_backend_testing::AccessibleRole::Text))
                .collect();
            assert_eq!(found.len(), 1, "one control labelled {label:?}");
            found[0].invoke_accessible_default_action();
        }

        fn has(&self, label: &str) -> bool {
            ElementHandle::find_by_accessible_label(&self.ui, label).next().is_some()
        }

        /// The next message the app sent the helper that isn't connection housekeeping.
        fn next_sent(&self) -> ClientMsg {
            loop {
                match self.sent.recv_timeout(Duration::from_secs(5)).expect("app sent nothing") {
                    ClientMsg::Hello { .. } | ClientMsg::Subscribe | ClientMsg::Status => {}
                    ClientMsg::AppFocus { .. } => {}
                    m => return m,
                }
            }
        }

        fn helper_says(&self, m: HelperMsg) {
            on_helper_event(&self.ui, client::Event::Msg(m));
        }

        fn files(&self) -> Vec<FileRow> {
            self.ui.get_files().iter().collect()
        }

        fn jobs(&self) -> Vec<JobRow> {
            self.ui.get_jobs().iter().collect()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            STATE.with(|s| s.borrow_mut().take());
        }
    }

    /// Accepts the app's connections and forwards every line it sends.
    fn fake_helper(sock: &std::path::Path) -> Receiver<ClientMsg> {
        let (tx, rx) = channel();
        let name = spindle_platform::ipc_name(sock).to_fs_name::<GenericFilePath>().unwrap().into_owned();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async move {
                let l = ListenerOptions::new().name(name).try_overwrite(true).create_tokio().unwrap();
                loop {
                    let Ok(s) = l.accept().await else { return };
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let mut lines = tokio::io::BufReader::new(s).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            if tx.send(from_line::<ClientMsg>(&line).unwrap()).is_err() {
                                return;
                            }
                        }
                    });
                }
            });
        });
        rx
    }

    #[test]
    fn drop_makes_rows_and_start_enqueues_them() {
        let rig = Rig::new(&["photo.png", "song.mp3", "notes.xyz", "pics/"], None);
        let rows = rig.files();
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["photo.png", "song.mp3", "notes.xyz", "pics"]);
        let by = |n: &str| rows.iter().find(|r| r.name == n).unwrap().clone();
        assert!(by("photo.png").choices.iter().any(|c| c == "WEBP"));
        assert!(by("song.mp3").choices.iter().any(|c| c == "FLAC"));
        assert_eq!(by("notes.xyz").choices.row_count(), 0, "unsupported: nothing to choose");
        assert!(by("pics").folder);
        // The full path is on the row (tooltip), the name alone may be elided.
        assert!(by("photo.png").path.ends_with("photo.png") && by("photo.png").path.len() > 9);

        rig.press("Remove notes.xyz");
        assert_eq!(rig.files().len(), 3);

        rig.ui.set_page(0);
        rig.press("Start");
        let ClientMsg::Enqueue { jobs, tag } = rig.next_sent() else { panic!("expected enqueue") };
        assert!(tag.is_some());
        assert!(jobs.iter().all(|j| j.options.get("quality").is_some_and(|q| q == "fast")));
        assert!(rig.files().is_empty(), "Start empties the list");
        assert!(rig.ui.get_convert_status().starts_with("Added"));
    }

    #[test]
    fn queue_follows_the_helper_and_sends_cancel_and_retry() {
        let rig = Rig::new(&["a.png", "b.png"], None);
        rig.press("Start");
        // Same target: one job with both inputs; the helper answers with one id per input.
        let ClientMsg::Enqueue { jobs, tag } = rig.next_sent() else { panic!("expected enqueue") };
        assert_eq!(jobs.len(), 1);
        let inputs = jobs[0].inputs.clone();
        assert_eq!(inputs.len(), 2);
        let ids = [JobId::new(), JobId::new()];
        rig.helper_says(HelperMsg::Accepted { job_ids: ids.to_vec(), tag, inputs: inputs.clone() });
        assert_eq!(rig.jobs().len(), 2);

        rig.ui.set_page(1);
        rig.helper_says(HelperMsg::Progress {
            job_id: ids[0],
            state: JobState::Running,
            percent: Some(40.0),
            speed: Some(2e6),
            eta_s: Some(3),
        });
        let a = &rig.jobs()[0];
        assert!((a.progress - 0.4).abs() < 1e-6);
        assert!(a.summary.contains("40%") && a.summary.contains("left"), "{}", a.summary);
        assert!(a.tip.ends_with("a.png"), "hover shows the full path: {}", a.tip);

        rig.press("Cancel a.png");
        assert_eq!(rig.next_sent(), ClientMsg::Cancel { job_id: Some(ids[0]), all: false });

        let out = rig.dir.path().join("a.webp");
        rig.helper_says(HelperMsg::Done {
            job_id: ids[0],
            output: WirePath(out.clone()),
            duration_ms: 5,
            in_bytes: 10,
            out_bytes: 2048,
            method: "libvips".into(),
            gpu_failed: None,
        });
        rig.helper_says(HelperMsg::Failed {
            job_id: ids[1],
            code: ErrorCode::CorruptFile,
            message: ErrorCode::CorruptFile.sentence().into(),
            detail: None,
        });
        let [a, b] = <[JobRow; 2]>::try_from(rig.jobs()).ok().unwrap();
        assert!(a.summary.starts_with("Done") && a.can_show && !a.can_cancel);
        assert!(a.tip.contains("→") && a.tip.ends_with("a.webp"));
        assert!(b.failed && b.can_retry);
        assert_eq!(b.summary.as_str(), ErrorCode::CorruptFile.sentence());
        assert!(rig.has("Show a.png in its folder") && !rig.has("Cancel a.png"));

        rig.press("Retry b.png");
        let ClientMsg::Enqueue { jobs, .. } = rig.next_sent() else { panic!("retry re-enqueues") };
        assert_eq!(jobs[0].inputs, vec![inputs[1].clone()]);
    }

    #[test]
    fn settings_load_save_and_keep_unknown_keys() {
        let rig = Rig::new(&[], Some(r#"{"quality":"balanced","idle_timeout_s":600,"later_key":7}"#));
        assert_eq!(rig.ui.get_quality_index(), 1, "Convert starts at the saved preset");
        let mut form = rig.ui.get_settings_form();
        assert_eq!((form.quality, form.idle_minutes), (1, 10));

        form.quality = 2;
        form.idle_minutes = 3;
        rig.ui.set_settings_form(form);
        rig.ui.invoke_settings_changed();
        mock_elapsed_time(Duration::from_millis(500));
        assert_eq!(rig.next_sent(), ClientMsg::ReloadSettings);
        let saved: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(rig.dir.path().join("config/settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(saved["quality"], "smallest");
        assert_eq!(saved["idle_timeout_s"], 180);
        assert_eq!(saved["later_key"], 7, "unknown keys survive a save");
    }

    #[test]
    fn empty_screens_say_so() {
        let rig = Rig::new(&[], None);
        assert!(rig.has("Drop files or folders here"));
        rig.ui.set_page(1);
        assert!(rig.has("No jobs yet."));
        rig.ui.set_page(2);
        assert!(rig.has("Nothing here yet. Finished conversions appear here."));
    }

    #[test]
    fn keyboard_reaches_the_pages() {
        use slint::platform::{Key, WindowEvent};
        let rig = Rig::new(&[], None);
        let key = |k: SharedString| {
            rig.ui.window().dispatch_event(WindowEvent::KeyPressed { text: k.clone() });
            rig.ui.window().dispatch_event(WindowEvent::KeyReleased { text: k });
        };
        // Tab to the second page in the sidebar (Queue), Enter opens it.
        key(Key::Tab.into());
        key(Key::Tab.into());
        key(Key::Return.into());
        assert_eq!(rig.ui.get_page(), 1);
        // The sidebar items are tabs for assistive technology too.
        rig.press("History");
        assert_eq!(rig.ui.get_page(), 2);
    }
}
