//! `khepri` binary: CLI | `--helper` | `--worker` (`CLAUDE.md` Layout).
//! convert/extract/compress/enqueue go through the helper; info/targets/history are local.

mod helper;
mod jobs;
mod limit;
mod output;
mod remote;
mod report;
mod worker;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use khepri_core::protocol::{HelperMsg, JobId, JobSpec, Op, to_line};
use khepri_core::{ArchiveKind, Category, Detected, Format, convert_targets, matrix::can_extract};
use khepri_platform::capabilities;
use report::Reporter;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "khepri", version, about = "Local file converter and archive tool")]
struct Cli {
    /// Print protocol messages (NDJSON) instead of human-readable lines.
    #[arg(long, global = true)]
    json: bool,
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
        /// Return once the jobs are queued (don't wait for them).
        #[arg(long)]
        no_wait: bool,
    },
    /// Queue conversions and return at once (for file-manager menus); same as
    /// `convert --no-wait`.
    Enqueue {
        #[arg(long = "to", value_name = "FORMAT", value_parser = parse_format)]
        to: Format,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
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
    let no_options = serde_json::Map::new;
    let ok = match &cli.cmd {
        Cmd::Convert { to, files, no_wait } => {
            return remote::run(
                rep,
                vec![spec(Op::Convert, files, Some(to.ext()), no_options())],
                files.clone(),
                !no_wait,
            );
        }
        Cmd::Enqueue { to, files } => {
            return remote::run(
                rep,
                vec![spec(Op::Convert, files, Some(to.ext()), no_options())],
                files.clone(),
                false,
            );
        }
        Cmd::Extract { archives, to, folder, password, no_wait } => {
            let mut options = no_options();
            options.insert("mode".into(), (if *folder { "folder" } else { "smart" }).into());
            if let Some(dir) = to {
                options.insert("into".into(), remote::absolute(dir).to_string_lossy().into_owned().into());
            }
            if let Some(pw) = password {
                options.insert("password".into(), pw.clone().into());
            }
            return remote::run(
                rep,
                vec![spec(Op::Extract, archives, None, options)],
                archives.clone(),
                !no_wait,
            );
        }
        Cmd::Compress { to, paths, no_wait } => {
            return remote::run(
                rep,
                vec![spec(Op::Compress, paths, Some(to.ext()), no_options())],
                paths.clone(),
                !no_wait,
            );
        }
        Cmd::Status => return remote::status(rep),
        Cmd::Cancel { id, all } => {
            let id = match id.as_deref().map(|s| s.parse::<ulid::Ulid>().map(JobId).map_err(|_| s)) {
                Some(Ok(id)) => Some(id),
                Some(Err(s)) => {
                    let f = remote::invalid_id(s);
                    eprintln!("khepri: {}", f.detail);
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
                eprintln!("khepri: {e:#}");
                false
            }
        },
        Cmd::Info { files } => info(rep, files),
        Cmd::History { limit } => history(rep, *limit),
    };
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
