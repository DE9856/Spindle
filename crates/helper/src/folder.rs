//! Folder jobs, "Convert contents > All images to JPG" (`CLAUDE.md` Folders).
//!
//! The helper only lists names here (it never opens user files): a file is taken when its
//! extension says it is in the chosen category, it isn't hidden, isn't already the target
//! format, and the pair is offered. The worker still detects by content and fails a file
//! whose name lies. Outputs go to a new sibling folder `Name (FMT)/` that mirrors the
//! structure (subfolders only with `recursive`).

use crate::output::Out;
use crate::{Refused, ext_format};
use spindle_core::paths::free_path;
use spindle_core::protocol::{JobSpec, Op, Refusal, WirePath};
use spindle_core::{Category, Detected, Format};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

/// More than this many files in one action is refused (menu, CLI); the app asks the user
/// first and then sends `options.many_files` (`Refusal::TooManyFiles`).
pub const MAX_FOLDER_FILES: usize = 500;
/// The cap for an app request the user confirmed: still bounded (job table, history rows).
pub const MAX_FOLDER_FILES_CONFIRMED: usize = 10_000;

/// `options.contents` of a convert job: `image`, `video` or `audio`.
pub fn parse_contents(s: &str) -> Option<Category> {
    match s {
        "image" | "images" => Some(Category::Image),
        "video" | "videos" => Some(Category::Video),
        "audio" => Some(Category::Audio),
        _ => None,
    }
}

fn noun(c: Category) -> &'static str {
    match c {
        Category::Image => "images",
        Category::Video => "videos",
        Category::Audio => "audio files",
        Category::Document => "documents",
        Category::Archive => "archives",
    }
}

fn shown(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

fn is_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().first() == Some(&b'.')
}

/// One expanded folder: per-file convert jobs and the output folder created for them.
#[derive(Debug)]
pub struct Expanded {
    pub jobs: Vec<JobSpec>,
    pub root: PathBuf,
}

/// Files of `dir` to convert, as paths relative to `dir`, in name order. Stops counting
/// past `limit`.
fn list(
    dir: &Path,
    take: &dyn Fn(Format) -> bool,
    recursive: bool,
    limit: usize,
) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        let mut entries: Vec<_> = match std::fs::read_dir(dir.join(&rel)) {
            Ok(rd) => rd.filter_map(Result::ok).collect(),
            Err(e) if rel.as_os_str().is_empty() => return Err(e),
            Err(_) => continue, // an unreadable subfolder: skip it, like any unsupported file
        };
        entries.sort_by_key(|e| e.file_name());
        let mut subdirs = Vec::new();
        for e in entries {
            let name = e.file_name();
            if is_hidden(&name) {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            // Symlinked folders are not followed (loops); symlinked files are fine.
            let is_file = ft.is_file() || (ft.is_symlink() && e.path().is_file());
            if ft.is_dir() {
                if recursive {
                    subdirs.push(rel.join(&name));
                }
            } else if is_file && ext_format(Path::new(&name)).is_some_and(take) {
                found.push(rel.join(&name));
                if found.len() > limit {
                    return Ok(found);
                }
            }
        }
        // Depth first, in name order.
        stack.extend(subdirs.into_iter().rev());
    }
    Ok(found)
}

/// `Photos` + JPG -> a new, empty `Photos (JPG)` next to it (`Photos (JPG) (1)` if taken),
/// or in `out.base` (the output rule). When that place can't be written, the new folder goes
/// into `out.fallback` instead.
fn create_root(dir: &Path, target: Format, out: Out<'_>) -> Result<PathBuf, String> {
    let fallback = out.fallback;
    let parent = match out.base {
        Some(b) => {
            std::fs::create_dir_all(b).map_err(|e| format!("can't create {}: {e}", shown(b)))?;
            b
        }
        None => dir.parent().filter(|p| !p.as_os_str().is_empty()).ok_or("can't convert a drive's root")?,
    };
    match create_root_in(parent, dir, target) {
        Err(e)
            if e.kind() == io::ErrorKind::PermissionDenied
                || e.kind() == io::ErrorKind::ReadOnlyFilesystem =>
        {
            match fallback {
                Some(fb) => std::fs::create_dir_all(fb).and_then(|()| create_root_in(fb, dir, target)),
                None => Err(e),
            }
        }
        r => r,
    }
    .map_err(|e| format!("can't create the output folder for {}: {e}", shown(dir)))
}

fn create_root_in(parent: &Path, dir: &Path, target: Format) -> io::Result<PathBuf> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_owned());
    let mut stem: OsString = dir.file_name().ok_or_else(|| bad("folder has no name"))?.to_owned();
    stem.push(format!(" ({})", target.ext().to_ascii_uppercase()));
    for _ in 0..100 {
        let candidate = free_path(parent, &stem, "", spindle_platform::PATH_RULES, |p| p.exists())
            .map_err(|e| bad(&e.to_string()))?;
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue, // raced: next name
            Err(e) => return Err(e),
        }
    }
    Err(bad("no free name"))
}

/// Expand a `convert` job with `options.contents` (inputs are folders) into one job per file.
/// `offered(d, target)` says whether this build converts `d` to the target; more than `limit`
/// files in all is refused (`Refusal::TooManyFiles`). Errors are one line for the user
/// (nothing is created then).
pub fn expand(
    spec: &JobSpec,
    category: Category,
    recursive: bool,
    fallback: Option<&Path>,
    offered: &dyn Fn(Detected, Format) -> bool,
    limit: usize,
) -> Result<Vec<Expanded>, Refused> {
    expand_in(spec, category, recursive, Out { base: None, fallback }, offered, limit)
}

/// [`expand`] with the output rule's base folder (`Name (FMT)/` goes there).
pub fn expand_in(
    spec: &JobSpec,
    category: Category,
    recursive: bool,
    place: Out<'_>,
    offered: &dyn Fn(Detected, Format) -> bool,
    limit: usize,
) -> Result<Vec<Expanded>, Refused> {
    let t = spec.target.as_deref().unwrap_or("");
    let target = Format::from_name(t).ok_or_else(|| format!("unknown target `{t}`"))?;
    let take = |f: Format| {
        f.category() == category && f != target && offered(Detected { format: f, animated: false }, target)
    };
    // List every folder first: refuse before creating anything.
    let mut listed = Vec::new();
    let mut total = 0;
    for input in &spec.inputs {
        let dir = &input.0;
        if !dir.is_dir() {
            return Err(format!("{} is not a folder", shown(dir)).into());
        }
        let files = list(dir, &take, recursive, limit - total)
            .map_err(|e| Refused::from(format!("can't read {}: {e}", shown(dir))))?;
        total += files.len();
        if total > limit {
            let hint =
                if limit == MAX_FOLDER_FILES { "; that many at once needs the Spindle app" } else { "" };
            return Err(Refused {
                message: format!("{} has more than {limit} {} to convert{hint}", shown(dir), noun(category)),
                reason: Some(Refusal::TooManyFiles),
            });
        }
        listed.push((dir, files));
    }
    if total == 0 {
        let names: Vec<String> = listed.iter().map(|(d, _)| shown(d)).collect();
        let what = if recursive { "" } else { " (subfolders aren't included)" };
        return Err(Refused::from(format!(
            "no {} to convert to {} in {}{what}",
            noun(category),
            t.to_ascii_uppercase(),
            names.join(", ")
        )));
    }
    let mut out = Vec::new();
    for (dir, files) in listed {
        if files.is_empty() {
            continue;
        }
        let root = create_root(dir, target, place)?;
        let jobs = files
            .into_iter()
            .map(|rel| {
                let into = rel.parent().map_or_else(|| root.clone(), |p| root.join(p));
                let mut options = serde_json::Map::new();
                options.insert("into".into(), serde_json::to_value(WirePath(into)).unwrap_or_default());
                JobSpec {
                    op: Op::Convert,
                    inputs: vec![WirePath(dir.join(rel))],
                    target: Some(target.ext().to_owned()),
                    options,
                    tool: None,
                    params: None,
                }
            })
            .collect();
        out.push(Expanded { jobs, root });
    }
    Ok(out)
}

/// Remove the empty folders under (and including) `root`, deepest first: what is left of a
/// folder job whose files failed. Non-empty folders stay (`remove_dir` refuses them).
pub fn prune_empty(root: &Path) {
    fn walk(d: &Path) {
        if let Ok(rd) = std::fs::read_dir(d) {
            for e in rd.filter_map(Result::ok) {
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    walk(&e.path());
                }
            }
        }
        let _ = std::fs::remove_dir(d);
    }
    walk(root);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn spec(dirs: &[&Path], target: &str) -> JobSpec {
        JobSpec {
            op: Op::Convert,
            inputs: dirs.iter().map(|d| WirePath(d.to_path_buf())).collect(),
            target: Some(target.into()),
            options: serde_json::Map::new(),
            tool: None,
            params: None,
        }
    }

    fn all(_: Detected, _: Format) -> bool {
        true
    }

    fn touch(p: &Path) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, b"x").unwrap();
    }

    fn into(j: &JobSpec) -> PathBuf {
        serde_json::from_value::<WirePath>(j.options["into"].clone()).unwrap().0
    }

    #[test]
    fn picks_by_name_and_mirrors_structure() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("Photos");
        for f in ["b.png", "a.PNG", "c.jpg", "d.mp3", ".hidden.png", "notes.txt", "sub/e.webp", ".git/f.png"]
        {
            touch(&d.join(f));
        }
        let top = expand(&spec(&[&d], "jpg"), Category::Image, false, None, &all, MAX_FOLDER_FILES).unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].root, t.path().join("Photos (JPG)"));
        assert!(top[0].root.is_dir());
        let names: Vec<_> =
            top[0].jobs.iter().map(|j| j.inputs[0].0.file_name().unwrap().to_owned()).collect();
        assert_eq!(
            names,
            ["a.PNG", "b.png"],
            "jpg already the target; mp3/txt/hidden skipped; top level only"
        );
        assert!(top[0].jobs.iter().all(|j| into(j) == top[0].root && j.target.as_deref() == Some("jpg")));

        let deep = expand(&spec(&[&d], "jpg"), Category::Image, true, None, &all, MAX_FOLDER_FILES).unwrap();
        assert_eq!(deep[0].root, t.path().join("Photos (JPG) (1)"), "existing output folder is not reused");
        let last = deep[0].jobs.last().unwrap();
        assert_eq!(last.inputs[0].0, d.join("sub/e.webp"));
        assert_eq!(into(last), deep[0].root.join("sub"));
        assert_eq!(deep[0].jobs.len(), 3, "hidden folders are skipped too");
    }

    #[test]
    fn refusals_create_nothing() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("Music");
        touch(&d.join("a.mp3"));
        touch(&d.join("sub/b.flac"));
        let e = expand(&spec(&[&d], "mp3"), Category::Audio, false, None, &all, MAX_FOLDER_FILES)
            .unwrap_err()
            .message;
        assert!(e.contains("no audio files to convert to MP3 in Music (subfolders"), "{e}");
        let e =
            expand(&spec(&[&d.join("a.mp3")], "wav"), Category::Audio, false, None, &all, MAX_FOLDER_FILES)
                .unwrap_err()
                .message;
        assert!(e.contains("not a folder"), "{e}");
        let none = |_: Detected, _: Format| false;
        assert!(
            expand(&spec(&[&d], "wav"), Category::Audio, true, None, &none, MAX_FOLDER_FILES).is_err(),
            "pair not offered"
        );

        let big = t.path().join("Big");
        fs::create_dir(&big).unwrap();
        for i in 0..=MAX_FOLDER_FILES {
            fs::write(big.join(format!("{i}.png")), b"x").unwrap();
        }
        let e =
            expand(&spec(&[&big], "jpg"), Category::Image, false, None, &all, MAX_FOLDER_FILES).unwrap_err();
        assert!(e.message.contains("more than 500 images"), "{}", e.message);
        assert_eq!(e.reason, Some(Refusal::TooManyFiles));
        let ok =
            expand(&spec(&[&big], "jpg"), Category::Image, false, None, &all, MAX_FOLDER_FILES + 1).unwrap();
        assert_eq!(ok[0].jobs.len(), MAX_FOLDER_FILES + 1, "a confirmed request takes them all");
        fs::remove_dir(&ok[0].root).unwrap();
        let mut left: Vec<_> = fs::read_dir(t.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["Big", "Music"], "no output folder created");
    }

    #[test]
    fn prune_keeps_files() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path().join("R");
        fs::create_dir_all(r.join("a/b")).unwrap();
        touch(&r.join("c/x.jpg"));
        prune_empty(&r);
        assert!(!r.join("a").exists());
        assert!(r.join("c/x.jpg").exists());
        fs::remove_file(r.join("c/x.jpg")).unwrap();
        prune_empty(&r);
        assert!(!r.exists());
    }
}
