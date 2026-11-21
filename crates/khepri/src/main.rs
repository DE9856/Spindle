//! `khepri` binary. Phase 1: the CLI runs jobs in-process. Later phases add
//! `enqueue` (menus -> helper), `--helper` and `--worker`.

mod helper;
mod jobs;
mod limit;
mod output;
mod report;
mod worker;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use khepri_core::protocol::{HelperMsg, JobId, to_line};
use khepri_core::{ArchiveKind, Category, Detected, Format, convert_targets, matrix::can_extract};
use khepri_platform::capabilities;
use report::Reporter;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Parser)]
#[command(name = "khepri", version, about = "Local file converter and archive tool")]
struct Cli {
    /// Print protocol messages (NDJSON) instead of human-readable lines.
    #[arg(long, global = true)]
    json: bool,
    /// Files to process at once (default: one per CPU core; 2 for video and archives).
    #[arg(long, short = 'j', global = true, value_name = "N", value_parser = clap::value_parser!(u16).range(1..))]
    jobs: Option<u16>,
    #[command(subcommand)]
    cmd: Cmd,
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
    },
    /// Pack files and folders into one archive.
    Compress {
        /// Archive format: zip, 7z, tar.gz, tar.zst.
        #[arg(long = "to", value_name = "FORMAT", value_parser = parse_archive)]
        to: ArchiveKind,
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// List conversion targets for a file (detected by content) or a MIME type.
    Targets {
        #[arg(long, conflicts_with_all = ["file", "dump"], required_unless_present_any = ["file", "dump"])]
        mime: Option<String>,
        file: Option<PathBuf>,
        /// Print the whole table (MIME type -> targets, plus extractable types) as JSON, for
        /// menus to cache instead of starting `khepri` on every right-click.
        #[arg(long, conflicts_with = "file")]
        dump: bool,
    },
    /// Recent jobs (newest first), from the helper's history.
    History {
        /// How many jobs to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show what Khepri detects in files.
    Info {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
}

fn parse_format(s: &str) -> Result<Format, String> {
    Format::from_name(s).ok_or_else(|| format!("unknown format `{s}`"))
}

fn parse_archive(s: &str) -> Result<ArchiveKind, String> {
    ArchiveKind::from_name(s)
        .ok_or_else(|| format!("can't create `{s}` archives (use zip, 7z, tar.gz, tar.zst)"))
}

/// Memory to plan per parallel job: a 12 MP photo peaks near 115 MB in libvips + libwebp;
/// leave room for bigger images and the rest of the system.
const MEMORY_PER_JOB: u64 = 512 * 1024 * 1024;

/// Default parallel jobs per kind (pools in `CLAUDE.md`): images/audio/docs one per core,
/// video remux 2 (disk-bound), archives 2; never more than available memory allows
/// (16 photos at once peaked at 1.85 GB).
fn default_jobs(kind: Pool) -> usize {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let by_kind = match kind {
        Pool::PerCore => cores,
        Pool::Remux | Pool::Archive => 2.min(cores),
    };
    let by_memory =
        khepri_platform::available_memory().map_or(usize::MAX, |m| (m / MEMORY_PER_JOB).max(1) as usize);
    by_kind.min(by_memory)
}

#[derive(Clone, Copy)]
enum Pool {
    PerCore,
    Remux,
    Archive,
}

/// Run a batch, `jobs` at a time; one failure never stops the rest. Results are reported as
/// each job finishes. Returns true if all succeeded.
fn batch(
    rep: Reporter,
    inputs: &[PathBuf],
    jobs: usize,
    run: impl Fn(&Path, &mut dyn khepri_engines::Progress) -> Result<jobs::Done, jobs::Failure> + Sync,
) -> bool {
    let ok = AtomicBool::new(true);
    let next = AtomicUsize::new(0);
    let one = |input: &Path| {
        let id = JobId::new();
        let mut progress = rep.progress(id);
        match run(input, &mut progress) {
            Ok(done) => rep.done(id, input, &done),
            Err(f) => {
                ok.store(false, Ordering::Relaxed);
                rep.failed(id, input, &f);
            }
        }
        khepri_platform::release_memory();
    };
    let workers = jobs.clamp(1, inputs.len().max(1));
    if workers == 1 {
        inputs.iter().for_each(|i| one(i));
    } else {
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    while let Some(input) = inputs.get(next.fetch_add(1, Ordering::Relaxed)) {
                        one(input);
                    }
                });
            }
        });
    }
    ok.into_inner()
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
                    targets: convert_targets(d, capabilities()),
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

/// `{"version", "convert": {mime: [ext..]}, "animated": {mime: [ext..]}, "extract": [mime..],
/// "aliases": {alias mime: primary mime}}`.
/// Keyed by the MIME types GNOME Files reports; `animated` holds the extra video targets for
/// animated GIF/WebP (the menu can't see animation from a MIME type).
fn dump_targets() -> String {
    use khepri_core::matrix::can_extract;
    let caps = capabilities();
    let mut convert = serde_json::Map::new();
    let mut animated = serde_json::Map::new();
    let mut extract = Vec::new();
    for f in Format::ALL {
        let still = convert_targets(Detected { format: *f, animated: false }, caps);
        if !still.is_empty() {
            convert.insert(f.mime().to_owned(), still.iter().map(|t| t.ext()).collect::<Vec<_>>().into());
        }
        let anim = convert_targets(Detected { format: *f, animated: true }, caps);
        let extra: Vec<&str> = anim.iter().filter(|t| !still.contains(t)).map(|t| t.ext()).collect();
        if !extra.is_empty() {
            animated.insert(f.mime().to_owned(), extra.into());
        }
        if can_extract(*f) {
            extract.push(f.mime());
        }
    }
    let aliases: serde_json::Map<_, _> =
        khepri_core::format::MIME_ALIASES.iter().map(|(a, f)| ((*a).to_owned(), f.mime().into())).collect();
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "convert": convert,
        "animated": animated,
        "extract": extract,
        "aliases": aliases,
    })
    .to_string()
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
    let Some(path) = khepri_platform::state_dir().map(|d| d.join("history.db")) else {
        eprintln!("khepri: no state folder (HOME unset)");
        return false;
    };
    if !path.exists() {
        if !rep.json {
            println!("No history yet.");
        }
        return true;
    }
    let h = match khepri_helper::history::History::open(&path) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("khepri: {}: {e}", path.display());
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
                let sentence = serde_json::from_value::<khepri_core::ErrorCode>(code.clone().into())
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
    let list = convert_targets(detected, capabilities());
    if rep.json {
        print!("{}", to_line(&HelperMsg::Targets { targets: list }));
    } else {
        for t in list {
            println!("{}", t.ext());
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    // Process roles that aren't CLI commands (CLAUDE.md: single binary, CLI | --helper | --worker).
    match std::env::args_os().nth(1).as_deref().and_then(|a| a.to_str()) {
        Some("--worker") => return worker::run(),
        Some("--helper") => return helper::run(),
        _ => {}
    }
    let cli = Cli::parse();
    let rep = Reporter { json: cli.json };
    let ok = match &cli.cmd {
        Cmd::Convert { to, files } => {
            let pool = if to.category() == Category::Video { Pool::Remux } else { Pool::PerCore };
            let n = cli.jobs.map(usize::from).unwrap_or_else(|| default_jobs(pool));
            batch(rep, files, n, |p, prog| jobs::convert(p, *to, prog))
        }
        Cmd::Extract { archives, to, folder, password } => {
            let mode = if *folder { jobs::ExtractMode::Folder } else { jobs::ExtractMode::Smart };
            let n = cli.jobs.map(usize::from).unwrap_or_else(|| default_jobs(Pool::Archive));
            batch(rep, archives, n, |p, prog| {
                jobs::extract(p, to.as_deref(), mode, password.as_deref(), None, prog)
            })
        }
        Cmd::Compress { to, paths } => {
            let id = JobId::new();
            let label = paths[0].as_path();
            match jobs::compress(paths, *to, &mut rep.progress(id)) {
                Ok(d) => {
                    rep.done(id, label, &d);
                    true
                }
                Err(f) => {
                    rep.failed(id, label, &f);
                    false
                }
            }
        }
        Cmd::Targets { dump: true, .. } => {
            println!("{}", dump_targets());
            true
        }
        Cmd::Targets { mime, file, .. } => match targets(rep, mime.as_deref(), file.as_deref()) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("khepri: {e:#}");
                false
            }
        },
        Cmd::Info { files } => info(rep, files),
        Cmd::History { limit } => history(rep, *limit),
    };
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
