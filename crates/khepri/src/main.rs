//! `khepri` binary. Phase 1: the CLI runs jobs in-process. Later phases add
//! `enqueue` (menus -> helper), `--helper` and `--worker`.

mod jobs;
mod limit;
mod output;
mod report;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use khepri_core::protocol::{HelperMsg, JobId, to_line};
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
        #[arg(long, conflicts_with = "file", required_unless_present = "file")]
        mime: Option<String>,
        file: Option<PathBuf>,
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

/// Run a batch; one failure never stops the rest. Returns true if all succeeded.
fn batch(
    rep: Reporter,
    inputs: &[PathBuf],
    mut run: impl FnMut(&Path, &mut dyn khepri_engines::Progress) -> Result<jobs::Done, jobs::Failure>,
) -> bool {
    let mut ok = true;
    for input in inputs {
        let id = JobId::new();
        let mut progress = rep.progress(id);
        match run(input, &mut progress) {
            Ok(done) => rep.done(id, input, &done),
            Err(f) => {
                ok = false;
                rep.failed(id, input, &f);
            }
        }
    }
    ok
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
    let cli = Cli::parse();
    let rep = Reporter { json: cli.json };
    let ok = match &cli.cmd {
        Cmd::Convert { to, files } => batch(rep, files, |p, prog| jobs::convert(p, *to, prog)),
        Cmd::Extract { archives, to, folder, password } => {
            let mode = if *folder { jobs::ExtractMode::Folder } else { jobs::ExtractMode::Smart };
            batch(rep, archives, |p, prog| jobs::extract(p, to.as_deref(), mode, password.as_deref(), prog))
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
        Cmd::Targets { mime, file } => match targets(rep, mime.as_deref(), file.as_deref()) {
            Ok(()) => true,
            Err(e) => {
                eprintln!("khepri: {e:#}");
                false
            }
        },
        Cmd::Info { files } => info(rep, files),
    };
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
