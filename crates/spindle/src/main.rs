//! `spindle` binary: CLI | `--helper` | `--worker` (`CLAUDE.md` Layout).
//! convert/extract/compress/enqueue go through the helper; info/targets/history are local.

mod helper;
mod jobs;
mod limit;
mod office_worker;
mod remote;
mod report;
mod worker;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use report::Reporter;
use serde::Serialize;
use spindle_core::protocol::{HelperMsg, JobId, JobSpec, Op, to_line};
use spindle_core::settings::Quality;
use spindle_core::{ArchiveKind, Category, Detected, Format, convert_targets, matrix::can_extract};
use spindle_platform::capabilities;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "spindle", version, about = "Local file converter and archive tool")]
struct Cli {
    /// Print protocol messages (NDJSON) instead of human-readable lines.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

/// What a folder job converts ("Convert contents > All images to").
#[derive(Clone, Copy, clap::ValueEnum)]
enum Contents {
    Image,
    Video,
    Audio,
}

impl Contents {
    fn category(self) -> Category {
        match self {
            Contents::Image => Category::Image,
            Contents::Video => Category::Video,
            Contents::Audio => Category::Audio,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Contents::Image => "image",
            Contents::Video => "video",
            Contents::Audio => "audio",
        }
    }
}

/// Folder-job flags shared by `convert` and `enqueue`.
#[derive(clap::Args)]
struct FolderArgs {
    /// The paths are folders: convert every file of this kind in them, into a new sibling
    /// folder `Name (FMT)/` (skips hidden files and files already in the target format).
    #[arg(long, value_enum)]
    contents: Option<Contents>,
    /// With --contents: include subfolders (mirrored in the output folder).
    #[arg(long, requires = "contents")]
    recursive: bool,
}

impl FolderArgs {
    fn options(&self) -> serde_json::Map<String, serde_json::Value> {
        let mut o = serde_json::Map::new();
        if let Some(c) = self.contents {
            o.insert("contents".into(), c.name().into());
            if self.recursive {
                o.insert("recursive".into(), true.into());
            }
        }
        o
    }
}

#[derive(Subcommand)]
enum MenuAction {
    /// Install the menu for this spindle binary (rerun after moving it).
    Install,
    /// Remove the menu.
    Uninstall,
}

#[derive(Subcommand)]
enum Cmd {
    /// Convert files to another format (output next to each source).
    Convert {
        /// Target format, e.g. jpg, webp, mp3, mp4.
        #[arg(long = "to", value_name = "FORMAT", value_parser = parse_format)]
        to: Format,
        #[arg(required = true)]
        files: Vec<PathBuf>,
        #[command(flatten)]
        folder: FolderArgs,
        /// Encoder effort: fast, balanced, smallest (default: the `quality` setting).
        #[arg(long, value_name = "PRESET", value_parser = parse_quality)]
        quality: Option<Quality>,
        /// Return once the jobs are queued (don't wait for them).
        #[arg(long)]
        no_wait: bool,
    },
    /// Queue a job and return at once (for file-manager menus; the helper notifies when the
    /// batch is done). Exactly one of --to (convert), --extract, --compress.
    Enqueue {
        /// Convert each file to this format.
        #[arg(long = "to", value_name = "FORMAT", value_parser = parse_format,
              required_unless_present_any = ["extract", "compress"], conflicts_with_all = ["extract", "compress"])]
        to: Option<Format>,
        /// Extract each archive next to it (smart: a single top folder is kept as is).
        #[arg(long, conflicts_with = "compress")]
        extract: bool,
        /// With --extract: always into a new folder named after the archive.
        #[arg(long, requires = "extract")]
        folder: bool,
        /// Pack all paths into one archive of this format.
        #[arg(long, value_name = "FORMAT", value_parser = parse_archive)]
        compress: Option<ArchiveKind>,
        #[command(flatten)]
        contents: FolderArgs,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Open the desktop app with these files (same as no arguments, plus paths; an open
    /// window gets them instead).
    App { paths: Vec<PathBuf> },
    /// Jobs queued or running in the helper.
    Status,
    /// Cancel a job, or all jobs.
    Cancel {
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        id: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Extract archives into a new folder named after each archive.
    Extract {
        #[arg(required = true)]
        archives: Vec<PathBuf>,
        /// Folder to extract into (default: next to the archive).
        #[arg(long = "to", value_name = "DIR")]
        to: Option<PathBuf>,
        /// Always create a folder named after the archive (default: keep a single top folder).
        #[arg(long)]
        folder: bool,
        /// Password for encrypted ZIPs (visible to other local users in the process list).
        #[arg(long)]
        password: Option<String>,
        /// Return once the jobs are queued (don't wait for them).
        #[arg(long)]
        no_wait: bool,
    },
    /// Pack files and folders into one archive.
    Compress {
        /// Archive format: zip, 7z, tar.gz, tar.zst.
        #[arg(long = "to", value_name = "FORMAT", value_parser = parse_archive)]
        to: ArchiveKind,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Compression effort: fast, balanced, smallest (default: the `quality` setting).
        #[arg(long, value_name = "PRESET", value_parser = parse_quality)]
        quality: Option<Quality>,
        /// Return once the job is queued (don't wait for it).
        #[arg(long)]
        no_wait: bool,
    },
    /// List conversion targets for a file (detected by content) or a MIME type.
    Targets {
        #[arg(long, conflicts_with_all = ["file", "dump"], required_unless_present_any = ["file", "dump"])]
        mime: Option<String>,
        file: Option<PathBuf>,
        /// Print the whole table (MIME type -> targets, plus extractable types) as JSON, for
        /// menus to cache instead of starting `spindle` on every right-click.
        #[arg(long, conflicts_with = "file")]
        dump: bool,
    },
    /// Recent jobs (newest first), from the helper's history.
    History {
        /// How many jobs to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Add or remove the right-click menu (GNOME Files; Explorer in a later step).
    Menu {
        #[command(subcommand)]
        action: MenuAction,
    },
    /// Show the settings file and the values in effect (defaults for anything not set).
    Settings,
    /// Show what Spindle detects in files; without files, the GPU encoders on this machine.
    Info {
        files: Vec<PathBuf>,
        /// Probe the GPU encoders again instead of using the cached result.
        #[arg(long, conflicts_with = "files")]
        reprobe: bool,
    },
}

fn parse_format(s: &str) -> Result<Format, String> {
    Format::from_name(s).ok_or_else(|| format!("unknown format `{s}`"))
}

fn parse_quality(s: &str) -> Result<Quality, String> {
    Quality::from_name(s).ok_or_else(|| format!("unknown preset `{s}` (use fast, balanced, smallest)"))
}

/// `options` plus `quality` when given (else the helper uses the setting).
fn with_quality(
    mut options: serde_json::Map<String, serde_json::Value>,
    q: Option<Quality>,
) -> serde_json::Map<String, serde_json::Value> {
    if let Some(q) = q {
        options.insert("quality".into(), q.as_str().into());
    }
    options
}

fn parse_archive(s: &str) -> Result<ArchiveKind, String> {
    ArchiveKind::from_name(s)
        .ok_or_else(|| format!("can't create `{s}` archives (use zip, 7z, tar.gz, tar.zst)"))
}

fn spec(
    op: Op,
    inputs: &[PathBuf],
    target: Option<&str>,
    options: serde_json::Map<String, serde_json::Value>,
) -> JobSpec {
    JobSpec {
        op,
        inputs: inputs.iter().map(|p| remote::absolute(p).into()).collect(),
        target: target.map(str::to_owned),
        options,
        tool: None,
        params: None,
    }
}

#[derive(Serialize)]
struct Info {
    path: String,
    bytes: u64,
    format: Format,
    mime: &'static str,
    category: Category,
    animated: bool,
    targets: Vec<Format>,
    extractable: bool,
}

/// `spindle --sandbox-check` (run by `spindle info`): set up the worker sandbox exactly as a
/// helper + worker would, in this throwaway process, and print one JSON array of
/// [`Layer`](spindle_core::sandbox::Layer)s.
fn sandbox_check() -> ExitCode {
    use spindle_core::sandbox::{Layer, Spec};
    let setup = spindle_platform::sandbox_setup().map(|()| "ready".to_owned());
    let mut layers = vec![Layer::from_result(spindle_platform::setup_layer_name(), &setup)];
    layers.extend(
        spindle_platform::sandbox_self(&Spec::default()).iter().map(|(n, r)| Layer::from_result(n, r)),
    );
    println!("{}", serde_json::to_string(&layers).expect("serializable"));
    ExitCode::SUCCESS
}

/// `spindle info` without files: which GPU encoders work (cached in `<state>/gpu.json`) and
/// which worker sandbox layers this machine has (checked live).
fn gpu_info(rep: Reporter, reprobe: bool) -> bool {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("spindle: own path: {e}");
            return false;
        }
    };
    // Same data as the app's About screen.
    let info = spindle_helper::gpu::machine_info(&exe, reprobe);
    if rep.json {
        println!("{}", serde_json::to_string(&info).expect("serializable"));
        return true;
    }
    let (r, sandbox, office) = (info.gpu, info.sandbox, info.office);
    println!("GPU encoders");
    if let Some(e) = &r.error {
        println!("  probe failed: {e} (CPU encoders are used)");
    }
    if r.encoders.is_empty() && r.error.is_none() {
        println!("  none in this build");
    }
    for e in &r.encoders {
        match (&e.detail, e.ok) {
            (_, true) => println!("  {:<12} ok", e.encoder),
            (Some(d), false) => println!("  {:<12} unavailable: {d}", e.encoder),
            (None, false) => println!("  {:<12} unavailable", e.encoder),
        }
    }
    println!("Worker sandbox");
    for l in &sandbox {
        let state = if l.active { "active" } else { "MISSING" };
        println!("  {:<13} {state}: {}", l.layer, l.detail);
    }
    if sandbox.iter().any(|l| !l.active) {
        println!("  (jobs still run, with the layers that are active)");
    }
    println!("Office documents");
    for (group, label) in
        spindle_core::DocGroup::ALL.into_iter().zip(["DOCX ODT RTF", "XLSX XLS ODS", "PPTX ODP"])
    {
        let engine = office.engine(group).map_or("not detected", |a| a.label());
        println!("  {label:<13} {engine}");
    }
    if let Some(dir) = &office.libreoffice {
        println!("  LibreOffice   {}", dir.display());
    }
    for n in &office.notes {
        println!("  note: {n}");
    }
    true
}

/// `spindle --gpu-probe` (run by [`spindle_helper::gpu`]): test-encode with every GPU encoder,
/// print the results as one JSON array.
fn gpu_probe() -> ExitCode {
    // Reads no user file and writes nothing: the tightest sandbox (proves GPU drivers work
    // under it). Debug builds skip it with `SPINDLE_NO_SANDBOX=1`.
    if !(cfg!(debug_assertions) && std::env::var_os("SPINDLE_NO_SANDBOX").is_some()) {
        for (layer, state) in spindle_platform::sandbox_self(&spindle_core::sandbox::Spec::default()) {
            if let Err(e) = state {
                eprintln!("spindle gpu probe: sandbox layer {layer} missing: {e}");
            }
        }
    }
    println!("{}", serde_json::to_string(&spindle_engines::gpu::probe()).expect("serializable"));
    ExitCode::SUCCESS
}

fn info(rep: Reporter, files: &[PathBuf]) -> bool {
    let mut ok = true;
    for path in files {
        match jobs::open_input(path) {
            Ok(o) => {
                let d = o.detected;
                let i = Info {
                    path: path.display().to_string(),
                    bytes: o.meta.len(),
                    format: d.format,
                    mime: d.format.mime(),
                    category: d.format.category(),
                    animated: d.animated,
                    targets: offered(d),
                    extractable: can_extract(d.format),
                };
                if rep.json {
                    println!("{}", serde_json::to_string(&i).expect("serializable"));
                } else {
                    let targets: Vec<_> = i.targets.iter().map(|t| t.ext()).collect();
                    println!("{}", i.path);
                    println!(
                        "  format    {} ({}){}",
                        d.format.ext(),
                        i.mime,
                        if d.animated { ", animated" } else { "" }
                    );
                    println!("  size      {} bytes", i.bytes);
                    if !targets.is_empty() {
                        println!("  convert   {}", targets.join(" "));
                    }
                    if i.extractable {
                        println!("  extract   yes");
                    }
                }
            }
            Err(f) => {
                ok = false;
                rep.failed(JobId::new(), path, &f);
            }
        }
    }
    ok
}

/// `{"version", "convert": {mime: [ext..]}, "animated": {mime: [ext..]}, "extract":
/// [mime..], "compress": [ext..], "contents": {image|video|audio: [ext..]}, "aliases":
/// {alias mime: primary mime}}`.
/// Keyed by the MIME types GNOME Files reports; `animated` holds the extra video targets for
/// GIF/WebP (the menu can't see animation from a MIME type). Only built pairs (`offered`).
fn dump_targets() -> String {
    use spindle_core::matrix::can_extract;
    let mut convert = serde_json::Map::new();
    let mut animated = serde_json::Map::new();
    let mut extract = Vec::new();
    for f in Format::ALL {
        let still = offered(Detected { format: *f, animated: false });
        if !still.is_empty() {
            convert.insert(f.mime().to_owned(), still.iter().map(|t| t.ext()).collect::<Vec<_>>().into());
        }
        let can_animate = matches!(f, Format::Gif | Format::WebP);
        let anim = if can_animate { offered(Detected { format: *f, animated: true }) } else { Vec::new() };
        let extra: Vec<&str> = anim.iter().filter(|t| !still.contains(t)).map(|t| t.ext()).collect();
        if !extra.is_empty() {
            animated.insert(f.mime().to_owned(), extra.into());
        }
        if can_extract(*f) {
            extract.push(f.mime());
        }
    }
    // Folder jobs: per category, every target some file of it can go to (matrix order).
    let mut contents = serde_json::Map::new();
    for c in [Contents::Image, Contents::Video, Contents::Audio] {
        let mut all: Vec<Format> = Vec::new();
        for f in Format::ALL.iter().filter(|f| f.category() == c.category()) {
            for t in offered(Detected { format: *f, animated: false }) {
                if !all.contains(&t) {
                    all.push(t);
                }
            }
        }
        all.sort_by_key(|t| Format::ALL.iter().position(|x| x == t));
        contents.insert(c.name().into(), all.iter().map(|t| t.ext()).collect::<Vec<_>>().into());
    }
    let aliases: serde_json::Map<_, _> =
        spindle_core::format::MIME_ALIASES.iter().map(|(a, f)| ((*a).to_owned(), f.mime().into())).collect();
    // Text formats have no magic: detection trusts only these extensions, but GNOME calls any
    // text file (`.log`, `.ini`, source) `text/plain`. The menu offers them by name too.
    let by_name: serde_json::Map<_, _> = [Format::Csv, Format::Md, Format::Txt]
        .iter()
        .map(|f| (f.mime().to_owned(), f.extensions().into()))
        .collect();
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "convert": convert,
        "animated": animated,
        "extract": extract,
        "compress": ArchiveKind::ALL.iter().map(|k| k.ext()).collect::<Vec<_>>(),
        "contents": contents,
        "aliases": aliases,
        "by_name": by_name,
    })
    .to_string()
}

fn menu(action: &MenuAction) -> ExitCode {
    let result = match action {
        MenuAction::Install => spindle_platform::menu::menu_exe()
            .and_then(|exe| spindle_platform::menu::install(&exe, &dump_targets()))
            .map(|done| {
                for f in &done.files {
                    println!("wrote {}", f.display());
                }
                for n in &done.notes {
                    println!("{n}");
                }
            }),
        MenuAction::Uninstall => spindle_platform::menu::uninstall().map(|removed| {
            if removed.is_empty() {
                println!("The menu was not installed.");
            }
            for f in &removed {
                println!("removed {}", f.display());
            }
        }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("spindle: menu: {e}");
            ExitCode::FAILURE
        }
    }
}

fn settings(rep: Reporter) -> bool {
    let path = spindle_platform::config_dir().map(|d| d.join("settings.json"));
    let (s, problem) = spindle_platform::load_settings();
    let values = serde_json::to_string_pretty(&s).expect("serializable");
    if rep.json {
        println!("{}", serde_json::json!({"path": path, "settings": s, "error": problem}));
    } else {
        match &path {
            Some(p) if p.exists() => println!("{}", p.display()),
            Some(p) => println!("{} (not created; all defaults)", p.display()),
            None => println!("no config folder (HOME not set); all defaults"),
        }
        println!("{values}");
    }
    if let Some(p) = &problem {
        eprintln!("spindle: settings file ignored: {p}");
    }
    problem.is_none()
}

fn ago(ms: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let s = ((now - ms) / 1000).max(0);
    match s {
        0..=59 => format!("{s} s ago"),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86_400),
    }
}

fn history(rep: Reporter, limit: usize) -> bool {
    let Some(path) = spindle_platform::state_dir().map(|d| d.join("history.db")) else {
        eprintln!("spindle: no state folder (HOME unset)");
        return false;
    };
    if !path.exists() {
        if !rep.json {
            println!("No history yet.");
        }
        return true;
    }
    let h = match spindle_helper::history::History::open(&path) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("spindle: {}: {e}", path.display());
            return false;
        }
    };
    let rows = h.recent(limit);
    if rep.json {
        for r in rows {
            println!("{}", serde_json::to_string(&r).expect("rows serialize"));
        }
        return true;
    }
    for r in rows {
        let input = match r.inputs.as_slice() {
            [one] => one.0.display().to_string(),
            many => format!("{} files", many.len()),
        };
        let what = match (r.state.as_str(), &r.output, &r.code) {
            ("done", Some(out), _) => format!("-> {}", out.0.display()),
            (_, _, Some(code)) => {
                let sentence = serde_json::from_value::<spindle_core::ErrorCode>(code.clone().into())
                    .map(|c| c.sentence().to_owned())
                    .unwrap_or_else(|_| code.clone());
                match &r.detail {
                    Some(d) if r.state == "cancelled" => format!("{sentence} ({d})"),
                    _ => sentence,
                }
            }
            (state, ..) => state.to_owned(),
        };
        println!("{:>12}  {:9}  {input} {what}", ago(r.created_ms), r.state);
    }
    true
}

/// Targets the menus and `targets` offer: matrix pairs this build has an engine for.
fn offered(d: Detected) -> Vec<Format> {
    convert_targets(d, capabilities()).into_iter().filter(|t| can_offer(d, *t)).collect()
}

/// A matrix pair this build can do here: an engine for it is built, and for an Office pair,
/// the program this machine would use is one this build drives (`engines::office::built_for`).
fn can_offer(d: Detected, t: Format) -> bool {
    if !spindle_engines::built(d, t) {
        return false;
    }
    if spindle_core::matrix::builtin_document(d.format, t) {
        return true;
    }
    match spindle_core::DocGroup::of(d.format) {
        Some(_) => {
            spindle_platform::office().engine_for(d.format).is_some_and(spindle_engines::office::built_for)
        }
        None => true,
    }
}

fn targets(rep: Reporter, mime: Option<&str>, file: Option<&Path>) -> anyhow::Result<()> {
    let detected = match (mime, file) {
        (Some(m), _) => {
            let format = Format::from_mime(m).with_context(|| format!("unknown MIME type `{m}`"))?;
            Detected { format, animated: false }
        }
        (None, Some(f)) => {
            jobs::open_input(f).map_err(|e| anyhow::anyhow!("{}: {}", e.code.sentence(), e.detail))?.detected
        }
        (None, None) => bail!("give a file or --mime"),
    };
    let list = offered(detected);
    if rep.json {
        print!("{}", to_line(&HelperMsg::Targets { targets: list }));
    } else {
        for t in list {
            println!("{}", t.ext());
        }
    }
    Ok(())
}

/// The desktop app; a second launch hands its paths to the open window.
fn app(paths: Vec<PathBuf>) -> ExitCode {
    let host = spindle_app::Host {
        offer: offered,
        targets_dump: dump_targets,
        libraries: spindle_engines::versions::libraries,
    };
    match spindle_app::run(paths, host) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("spindle: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    // Process roles that aren't CLI commands (CLAUDE.md: single binary, CLI | --helper | --worker).
    match std::env::args_os().nth(1).as_deref().and_then(|a| a.to_str()) {
        Some("--worker") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            return match args.first().map(String::as_str) {
                Some("--office") => office_worker::run(args.get(1).map(String::as_str)),
                _ => worker::run(),
            };
        }
        Some("--helper") => return helper::run(),
        Some("--gpu-probe") => return gpu_probe(),
        Some("--sandbox-check") => return sandbox_check(),
        // No arguments: the desktop app (one binary, user 2026-11-27).
        None => return app(Vec::new()),
        _ => {}
    }
    let cli = Cli::parse();
    let rep = Reporter { json: cli.json };
    let no_options = serde_json::Map::new;
    let ok = match &cli.cmd {
        Cmd::Convert { to, files, folder, quality, no_wait } => {
            return remote::run(
                rep,
                vec![spec(Op::Convert, files, Some(to.ext()), with_quality(folder.options(), *quality))],
                files.clone(),
                remote::Mode::cli(*no_wait),
            );
        }
        Cmd::Enqueue { to, extract, folder, compress, contents, paths } => {
            if contents.contents.is_some() && to.is_none() {
                eprintln!("spindle: --contents needs --to");
                return ExitCode::from(2);
            }
            let job = match (to, compress) {
                (Some(to), _) => spec(Op::Convert, paths, Some(to.ext()), contents.options()),
                (None, Some(kind)) => spec(Op::Compress, paths, Some(kind.ext()), no_options()),
                (None, None) => {
                    debug_assert!(*extract);
                    let mut options = no_options();
                    options.insert("mode".into(), (if *folder { "folder" } else { "smart" }).into());
                    spec(Op::Extract, paths, None, options)
                }
            };
            return remote::run(rep, vec![job], paths.clone(), remote::Mode::Menu);
        }
        Cmd::Extract { archives, to, folder, password, no_wait } => {
            let mut options = no_options();
            options.insert("mode".into(), (if *folder { "folder" } else { "smart" }).into());
            if let Some(dir) = to {
                let into = spindle_core::protocol::WirePath(remote::absolute(dir));
                options.insert("into".into(), serde_json::to_value(into).unwrap_or_default());
            }
            if let Some(pw) = password {
                options.insert("password".into(), pw.clone().into());
            }
            return remote::run(
                rep,
                vec![spec(Op::Extract, archives, None, options)],
                archives.clone(),
                remote::Mode::cli(*no_wait),
            );
        }
        Cmd::Compress { to, paths, quality, no_wait } => {
            return remote::run(
                rep,
                vec![spec(Op::Compress, paths, Some(to.ext()), with_quality(no_options(), *quality))],
                paths.clone(),
                remote::Mode::cli(*no_wait),
            );
        }
        Cmd::App { paths } => return app(paths.iter().map(|p| remote::absolute(p)).collect()),
        Cmd::Status => return remote::status(rep),
        Cmd::Menu { action } => return menu(action),
        Cmd::Cancel { id, all } => {
            let id = match id.as_deref().map(|s| s.parse::<ulid::Ulid>().map(JobId).map_err(|_| s)) {
                Some(Ok(id)) => Some(id),
                Some(Err(s)) => {
                    let f = remote::invalid_id(s);
                    eprintln!("spindle: {}", f.detail);
                    return ExitCode::from(2);
                }
                None => None,
            };
            return remote::cancel(rep, id, *all);
        }
        Cmd::Targets { dump: true, .. } => {
            println!("{}", dump_targets());
            true
        }
        Cmd::Targets { mime, file, .. } => match targets(rep, mime.as_deref(), file.as_deref()) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("spindle: {e:#}");
                false
            }
        },
        Cmd::Info { files, reprobe } if files.is_empty() => gpu_info(rep, *reprobe),
        Cmd::Info { files, .. } => info(rep, files),
        Cmd::Settings => settings(rep),
        Cmd::History { limit } => history(rep, *limit),
    };
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
