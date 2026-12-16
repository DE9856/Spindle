//! Malicious inputs, run in `spindle --worker` (`tests/fixtures/malicious/`): each must be refused with the
//! right code (or safely handled), write nothing outside the target, leave no partial output,
//! and keep memory under a cap. Worker-sandbox checks (no exec/sockets/outside writes) come
//! with phase 4; "helper survives" with phase 2.

#[path = "../common/mod.rs"]
mod common;

use common::{Outcome, fixtures, tree, worker_job};
use std::fs;
use std::path::Path;

/// Peak RSS of any child so far, in MB (Linux).
#[cfg(target_os = "linux")]
fn children_peak_rss_mb() -> u64 {
    #[repr(C)]
    struct Rusage {
        times: [i64; 4],
        maxrss_kb: i64,
        rest: [i64; 13],
    }
    unsafe extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }
    const RUSAGE_CHILDREN: i32 = -1;
    let mut r = Rusage { times: [0; 4], maxrss_kb: 0, rest: [0; 13] };
    // SAFETY: valid out-pointer to a struct with the kernel's rusage layout (x86_64/aarch64).
    unsafe { getrusage(RUSAGE_CHILDREN, &mut r) };
    r.maxrss_kb as u64 / 1024
}

/// Peak memory any single job may use (measured on Linux).
#[cfg(target_os = "linux")]
const MEMORY_CAP_MB: u64 = 400;

#[derive(Debug, Clone, Copy)]
enum Want {
    /// Refused with this code, nothing written.
    Refused(&'static str),
    /// Extracts; only these entries appear (relative to the output).
    Extracts(&'static [&'static str]),
    /// Converts (the input is hostile, the output safe); the output contains these strings.
    Converts(&'static [&'static str]),
}

/// Work two levels deep so `../../x` would still land inside the temp dir (and be seen).
/// The input is `tests/fixtures/malicious/<file>`, or `bytes` for inputs too big to commit.
fn run(file: &str, bytes: Option<&[u8]>, op: &[&str]) -> (Outcome, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("a/b");
    fs::create_dir_all(&work).unwrap();
    match bytes {
        Some(b) => fs::write(work.join(file), b).unwrap(),
        None => {
            fs::copy(fixtures().join("malicious").join(file), work.join(file)).unwrap();
        }
    }
    // Straight to the worker (the process that parses), so its memory counts as our child's.
    (worker_job(&work, op, file), tmp)
}

fn check(file: &str, bytes: Option<&[u8]>, op: &[&str], want: Want) -> Result<(), String> {
    let (out, tmp) = run(file, bytes, op);
    let everything = tree(tmp.path());
    match (want, out) {
        (Want::Refused(code), Outcome::Failed { code: got, detail }) => {
            if got != code {
                return Err(format!("code {got} ({detail}), want {code}"));
            }
            let expected = vec!["a/".to_owned(), "a/b/".to_owned(), format!("a/b/{file}")];
            if everything != expected {
                return Err(format!("left files: {everything:?}"));
            }
        }
        (Want::Extracts(entries), Outcome::Done { output, .. }) => {
            let got = tree(&output);
            if got != entries {
                return Err(format!("extracted {got:?}, want {entries:?}"));
            }
            let outside: Vec<_> =
                everything.iter().filter(|p| !p.starts_with("a/b/")).filter(|p| !p.ends_with('/')).collect();
            if !outside.is_empty() {
                return Err(format!("written outside: {outside:?}"));
            }
            // No symlink may point outside the output folder.
            for p in walk_links(&output) {
                let target = fs::read_link(&p).unwrap();
                if target.is_absolute() || target.components().any(|c| c == std::path::Component::ParentDir) {
                    return Err(format!("dangerous link kept: {} -> {}", p.display(), target.display()));
                }
            }
        }
        (Want::Converts(needles), Outcome::Done { output, .. }) => {
            let body = fs::read(&output).map_err(|e| format!("output {}: {e}", output.display()))?;
            let body = String::from_utf8_lossy(&body);
            if let Some(n) = needles.iter().find(|n| !body.contains(**n)) {
                return Err(format!("output lacks {n:?}"));
            }
            let outside: Vec<_> =
                everything.iter().filter(|p| !p.starts_with("a/b/")).filter(|p| !p.ends_with('/')).collect();
            if !outside.is_empty() {
                return Err(format!("written outside: {outside:?}"));
            }
        }
        (want, got) => return Err(format!("{got:?}, want {want:?}")),
    }
    Ok(())
}

fn walk_links(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd {
            let p = e.unwrap().path();
            let m = fs::symlink_metadata(&p).unwrap();
            if m.file_type().is_symlink() {
                out.push(p);
            } else if m.is_dir() {
                out.extend(walk_links(&p));
            }
        }
    }
    out
}

/// One test so the children run one at a time (the memory check reads all children).
#[test]
fn malicious_inputs_are_handled() {
    let extract: &[&str] = &["extract", "--folder"];
    let refused = Want::Refused("safety_refused");
    let corrupt = Want::Refused("corrupt_file");
    let cases: Vec<(&str, &[&str], Want)> = vec![
        // Path escapes refuse the whole archive.
        ("zip-slip.zip", extract, refused),
        ("zip-slip-backslash.zip", extract, refused),
        ("drive-letter.zip", extract, refused),
        ("absolute-path.tar", extract, refused),
        // Reserved device names: refused on Windows, plain names on Linux.
        (
            "reserved-name.zip",
            extract,
            if cfg!(windows) { refused } else { Want::Extracts(&["docs/", "docs/CON", "docs/ok.txt"]) },
        ),
        // Links: outside-pointing ones are skipped; writing through one refuses.
        ("symlink-escape.tar", extract, Want::Extracts(&["link/", "link/passwd"])),
        ("symlink-write-through.tar", extract, refused),
        ("hardlink-escape.tar", extract, refused),
        ("device.tar", extract, Want::Extracts(&["ok.txt"])),
        // Bombs.
        // Overlapping ZIP (300 entries, one 10 MB stream): libarchive's seekable reader indexes
        // entries by local-header offset, so they collapse to one; 10 MB is written, not 3 GB.
        ("bomb-overlap.zip", extract, Want::Extracts(&["f000"])),
        ("bomb-ratio.tar.zst", extract, refused),
        ("entries-200k.tar.gz", extract, refused),
        ("huge-dimensions.png", &["convert", "--to", "jpg"], refused),
        // Truncated / corrupt.
        ("truncated.jpg", &["convert", "--to", "png"], corrupt),
        ("truncated.png", &["convert", "--to", "jpg"], corrupt),
        ("truncated.webp", &["convert", "--to", "png"], corrupt),
        ("truncated.tiff", &["convert", "--to", "png"], corrupt),
        ("truncated.flac", &["convert", "--to", "mp3"], corrupt),
        ("truncated.wav", &["convert", "--to", "flac"], corrupt),
        ("truncated.m4a", &["convert", "--to", "mp3"], corrupt),
        ("truncated.mp4", &["convert", "--to", "mkv"], corrupt),
        ("truncated.zip", extract, corrupt),
        ("truncated.7z", extract, corrupt),
        ("truncated.tar.gz", extract, corrupt),
        // Documents (phase 6).
        // The zip crate (under calamine) refuses to inflate past the declared size.
        ("bomb-understated.xlsx", &["convert", "--to", "csv"], corrupt),
        ("bomb-declared.xlsx", &["convert", "--to", "csv"], refused),
        ("cols-over-cap.csv", &["convert", "--to", "xlsx"], refused),
        ("typst-injection.md", &["convert", "--to", "pdf"], Want::Converts(&["%PDF"])),
        (
            "script.md",
            &["convert", "--to", "html"],
            Want::Converts(&["Content-Security-Policy", "default-src 'none'"]),
        ),
        ("one-line.txt", &["convert", "--to", "pdf"], Want::Converts(&["%PDF"])),
    ];
    // Too big to commit (2+ MB): one row past Excel's 1,048,576.
    let rows_over_cap = "1\n".repeat(1_048_577).into_bytes();
    let generated: Vec<(&str, &[u8], &[&str], Want)> =
        vec![("rows-over-cap.csv", &rows_over_cap, &["convert", "--to", "xlsx"], refused)];
    assert!(!Path::new("/tmp/spindle-evil.txt").exists(), "leftover from an earlier run");
    let mut failures = Vec::new();
    for (file, op, want) in &cases {
        if let Err(e) = check(file, None, op, *want) {
            failures.push(format!("{file}: {e}"));
        }
    }
    for (file, bytes, op, want) in &generated {
        if let Err(e) = check(file, Some(bytes), op, *want) {
            failures.push(format!("{file}: {e}"));
        }
    }
    assert!(!Path::new("/tmp/spindle-evil.txt").exists(), "absolute-path entry escaped");
    // Every malicious fixture must be covered here.
    let mut on_disk: Vec<String> = fs::read_dir(fixtures().join("malicious"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    on_disk.sort();
    for f in on_disk {
        if !cases.iter().any(|(c, ..)| *c == f) {
            failures.push(format!("{f}: fixture has no expectation in tests/safety"));
        }
    }
    #[cfg(target_os = "linux")]
    {
        let peak = children_peak_rss_mb();
        println!("peak child RSS: {peak} MB");
        if peak > MEMORY_CAP_MB {
            failures.push(format!("a job used {peak} MB (cap {MEMORY_CAP_MB} MB)"));
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
