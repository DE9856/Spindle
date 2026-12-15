//! Output files, owned by the helper (Phase 4: the sandboxed worker may write only into what it
//! is given). Per job: [`prepare`] reserves a free name next to the source (or in the folder
//! job's mirrored folder, or `Downloads/Spindle` when the source folder is read-only) by
//! creating an empty `<out>.part` file or `<out>.part/` staging folder. The worker writes into
//! it; on success [`Pending::commit`] flushes it, copies the source mtime and renames it into
//! place without replacing anything. Dropping an uncommitted [`Pending`] deletes the `.part`,
//! so a failure leaves nothing behind. Only names are looked at here, never file contents.

use spindle_core::matrix::writes_folder;
use spindle_core::paths::{PathError, free_path, output_stem, part_path};
use spindle_core::protocol::{JobSpec, Op, WirePath};
use spindle_core::{ArchiveKind, Format, PathRules};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How often to retry when another process grabs our name between check and create.
const RACE_RETRIES: usize = 16;

#[derive(Debug)]
pub enum OutputError {
    Path(PathError),
    Io(io::Error),
    /// The worker reported an output that isn't (inside) the `.part` it was given.
    Unexpected(PathBuf),
}

impl std::fmt::Display for OutputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OutputError::Path(e) => write!(f, "{e}"),
            OutputError::Io(e) => write!(f, "{e}"),
            OutputError::Unexpected(p) => write!(f, "worker reported an unexpected output {}", p.display()),
        }
    }
}

impl From<io::Error> for OutputError {
    fn from(e: io::Error) -> Self {
        OutputError::Io(e)
    }
}

impl From<PathError> for OutputError {
    fn from(e: PathError) -> Self {
        OutputError::Path(e)
    }
}

impl OutputError {
    pub fn code(&self) -> spindle_core::ErrorCode {
        use spindle_core::ErrorCode;
        match self {
            OutputError::Path(e) => e.into(),
            OutputError::Io(e) => match e.kind() {
                io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => ErrorCode::OutOfSpace,
                io::ErrorKind::InvalidFilename => ErrorCode::PathError,
                _ => ErrorCode::IoError,
            },
            OutputError::Unexpected(_) => ErrorCode::WorkerCrash,
        }
    }

    fn unwritable(&self) -> bool {
        matches!(self, OutputError::Io(e) if matches!(e.kind(), io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem))
    }
}

/// Taken = something exists at the path (not following links) or at its `.part` (unless that
/// `.part` is `own`, the staging folder an item is being hoisted out of).
fn taken(p: &Path, own: Option<&Path>) -> bool {
    let part = part_path(p);
    fs::symlink_metadata(p).is_ok() || (own != Some(part.as_path()) && fs::symlink_metadata(&part).is_ok())
}

/// A name slot: `dir/stem[ (n)][.ext]`.
#[derive(Debug, Clone)]
struct Slot {
    dir: PathBuf,
    stem: OsString,
    ext: String,
    rules: PathRules,
    /// Our own staging folder, which doesn't block the name of the item hoisted out of it.
    own: Option<PathBuf>,
}

impl Slot {
    fn pick(&self) -> Result<PathBuf, PathError> {
        free_path(&self.dir, &self.stem, &self.ext, self.rules, |p| taken(p, self.own.as_deref()))
    }

    /// Reserve a free name by creating its `.part` with `create`; retries on races.
    fn reserve(&self, create: impl Fn(&Path) -> io::Result<()>) -> Result<PathBuf, OutputError> {
        for _ in 0..RACE_RETRIES {
            let final_path = self.pick()?;
            match create(&part_path(&final_path)) {
                Ok(()) => return Ok(final_path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(PathError::NoFreeName.into())
    }

    /// Move `part` to the reserved name, or the next free one if it was taken meanwhile.
    /// Never replaces an existing file: files go through `hard_link`, which fails if the name
    /// exists (atomic no-replace). Filesystems without hard links (FAT, some network shares)
    /// and folders fall back to check-then-rename.
    fn commit(&self, part: &Path, reserved: &Path, is_file: bool) -> Result<PathBuf, OutputError> {
        let mut dest = reserved.to_path_buf();
        let mut try_link = is_file;
        for _ in 0..RACE_RETRIES {
            if try_link {
                match fs::hard_link(part, &dest) {
                    Ok(()) => {
                        remove_retrying(part, false)?;
                        return Ok(dest);
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                        dest = self.pick()?;
                        continue;
                    }
                    Err(_) => try_link = false,
                }
            }
            if fs::symlink_metadata(&dest).is_err() {
                rename_retrying(part, &dest)?;
                return Ok(dest);
            }
            dest = self.pick()?;
        }
        Err(PathError::NoFreeName.into())
    }
}

/// Windows: a file the exited worker (or an antivirus scan) still holds can't be renamed or
/// deleted for a few ms after the process is gone, so retry briefly there.
const WINDOWS_RETRIES: usize = if cfg!(windows) { 20 } else { 1 };

fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    let mut last = Ok(());
    for attempt in 0..WINDOWS_RETRIES {
        last = fs::rename(from, to);
        if last.is_ok() || attempt + 1 == WINDOWS_RETRIES {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    last
}

fn remove_retrying(p: &Path, dir: bool) -> io::Result<()> {
    let mut last = Ok(());
    for attempt in 0..WINDOWS_RETRIES {
        last = if dir { fs::remove_dir_all(p) } else { fs::remove_file(p) };
        match &last {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) if attempt + 1 == WINDOWS_RETRIES => break,
            Err(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    last
}

/// Delete files or folders (not following links), retrying briefly on Windows. Best effort.
pub fn remove_paths(paths: &[PathBuf]) {
    for p in paths {
        if let Ok(m) = fs::symlink_metadata(p) {
            let _ = remove_retrying(p, m.is_dir());
        }
    }
}

/// Flush a folder so a rename inside it is durable. Best effort: works on Linux; on
/// Windows a folder can't be opened this way and NTFS journals renames itself.
fn sync_dir(dir: &Path) {
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

/// Let the sandboxed worker write `p` (Windows: Low integrity label). On failure the worker
/// sees it and runs without that layer, so only log.
fn let_worker_write(p: &Path) {
    if let Err(e) = spindle_platform::label_for_worker(p) {
        eprintln!("spindle helper: {}: worker write label: {e}", p.display());
    }
}

/// Outputs end up like any other new file (no Low label left from the worker).
fn unlabel(p: &Path) {
    if let Err(e) = spindle_platform::unlabel_after_worker(p) {
        eprintln!("spindle helper: {}: removing the worker label: {e}", p.display());
    }
}

/// An output the worker writes into: one `.part` file, or a `.part/` staging folder.
#[derive(Debug)]
pub struct Pending {
    slot: Slot,
    final_path: PathBuf,
    part: PathBuf,
    is_dir: bool,
}

impl Pending {
    /// Reserve `dir/stem.ext` (or `stem (n).ext`) by creating an empty `.part` file.
    pub fn file(dir: &Path, stem: &OsStr, ext: &str, rules: PathRules) -> Result<Self, OutputError> {
        let slot =
            Slot { dir: dir.to_path_buf(), stem: stem.to_owned(), ext: ext.to_owned(), rules, own: None };
        let final_path =
            slot.reserve(|p| OpenOptions::new().write(true).create_new(true).open(p).map(drop))?;
        let part = part_path(&final_path);
        let_worker_write(&part);
        Ok(Pending { part, slot, final_path, is_dir: false })
    }

    /// Reserve `dir/stem` (or `stem (n)`) by creating an empty `stem.part` folder.
    pub fn dir(dir: &Path, stem: &OsStr, rules: PathRules) -> Result<Self, OutputError> {
        let slot =
            Slot { dir: dir.to_path_buf(), stem: stem.to_owned(), ext: String::new(), rules, own: None };
        // create_dir (not _all) fails if it exists, so we only ever delete a folder we made.
        let final_path = slot.reserve(|p: &Path| fs::create_dir(p))?;
        let part = part_path(&final_path);
        let_worker_write(&part);
        Ok(Pending { part, slot, final_path, is_dir: true })
    }

    /// What the worker writes into.
    pub fn part(&self) -> &Path {
        &self.part
    }

    pub fn is_dir(&self) -> bool {
        self.is_dir
    }

    /// Empty the `.part` again (before retrying a crashed worker).
    pub fn reset(&self) -> io::Result<()> {
        if self.is_dir {
            remove_retrying(&self.part, true)?;
            fs::create_dir(&self.part)?;
            let_worker_write(&self.part);
            Ok(())
        } else {
            OpenOptions::new().write(true).open(&self.part)?.set_len(0)
        }
    }

    /// Finish the job: `reported` is the worker's `done.output`. A file job reports the
    /// `.part` itself. An extraction reports the staging folder (kept, renamed to the archive's
    /// name) or the one item in it to put directly in the output folder ("Extract here" with a
    /// single top folder, or a bare compressed file). Returns the final path.
    pub fn commit(mut self, reported: &Path, mtime: Option<SystemTime>) -> Result<PathBuf, OutputError> {
        unlabel(&self.part);
        let dest = if !self.is_dir {
            if reported != self.part {
                return Err(OutputError::Unexpected(reported.to_owned()));
            }
            let file = OpenOptions::new().write(true).open(&self.part)?;
            if let Some(t) = mtime {
                file.set_modified(t)?;
            }
            // Flush data before the rename, so the final name never points at a partial file
            // after a power cut (user decision 2026-11-21: durability over ~0.5 s/GB).
            file.sync_all()?;
            drop(file); // Windows can't rename an open file
            self.slot.commit(&self.part, &self.final_path, true)?
        } else if reported == self.part {
            self.commit_dir()?
        } else if reported.parent() == Some(self.part.as_path()) {
            self.hoist(reported)?
        } else {
            return Err(OutputError::Unexpected(reported.to_owned()));
        };
        self.part.clear(); // committed: nothing to clean up
        sync_dir(&self.slot.dir);
        Ok(dest)
    }

    /// A cancelled extraction keeps its finished files (CLAUDE.md Failure handling): place them
    /// like a finished one (a single top folder directly, else the archive-named folder).
    /// Returns where they went and how many files, or `None` when nothing was finished.
    pub fn keep_finished(mut self) -> Result<Option<(PathBuf, u64)>, OutputError> {
        if !self.is_dir {
            return Ok(None);
        }
        let kept = count_files(&self.part);
        if kept == 0 {
            return Ok(None);
        }
        unlabel(&self.part);
        let top: Vec<PathBuf> =
            fs::read_dir(&self.part)?.map(|e| e.map(|e| e.path())).collect::<Result<_, _>>()?;
        let single_dir = match top.as_slice() {
            [only] => fs::symlink_metadata(only).map(|m| m.is_dir()).unwrap_or(false),
            _ => false,
        };
        let dest = if single_dir { self.hoist(&top[0])? } else { self.commit_dir()? };
        self.part.clear();
        sync_dir(&self.slot.dir);
        Ok(Some((dest, kept)))
    }

    fn commit_dir(&self) -> Result<PathBuf, OutputError> {
        // Extracted files: one filesystem flush instead of an fsync per file.
        spindle_platform::sync_filesystem(&self.part);
        self.slot.commit(&self.part, &self.final_path, false)
    }

    /// Move the one item in the staging folder out to the output folder under a free name,
    /// then remove the (now empty) staging folder.
    fn hoist(&self, item: &Path) -> Result<PathBuf, OutputError> {
        let meta = fs::symlink_metadata(item)?;
        if meta.file_type().is_symlink() {
            return Err(OutputError::Unexpected(item.to_owned()));
        }
        let name = item.file_name().ok_or(PathError::NoFreeName)?;
        let (stem, ext) = if meta.is_dir() {
            (name.to_owned(), String::new())
        } else {
            let p = Path::new(name);
            let ext = p.extension().and_then(OsStr::to_str).unwrap_or("").to_owned();
            let stem =
                if ext.is_empty() { name.to_owned() } else { p.file_stem().unwrap_or(name).to_owned() };
            (stem, ext)
        };
        spindle_platform::sync_filesystem(&self.part);
        let slot = Slot {
            dir: self.slot.dir.clone(),
            stem,
            ext,
            rules: self.slot.rules,
            own: Some(self.part.clone()),
        };
        let dest = slot.commit(item, &slot.pick()?, false)?;
        // Anything else the worker left in staging goes with it.
        remove_retrying(&self.part, true)?;
        Ok(dest)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.part.as_os_str().is_empty() {
            // Does not follow symlinks inside the folder.
            let _ = remove_retrying(&self.part, self.is_dir);
        }
    }
}

/// A job's private scratch folder, `<base>/<job_id>` (CLAUDE.md: scratch is local, deleted
/// with the job). The worker's `TMPDIR`; Phase 4 makes it the only place besides the `.part`
/// the worker may write. Dropping it deletes it.
#[derive(Debug)]
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn create(base: &Path, name: &str) -> io::Result<Scratch> {
        fs::create_dir_all(base)?;
        let dir = base.join(name);
        fs::create_dir(&dir)?;
        let_worker_write(&dir);
        Ok(Scratch(dir))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Empty it again (before retrying a crashed worker).
    pub fn reset(&self) -> io::Result<()> {
        remove_retrying(&self.0, true)?;
        fs::create_dir(&self.0)?;
        let_worker_write(&self.0);
        Ok(())
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = remove_retrying(&self.0, true);
    }
}

/// Files (not folders) under `dir`, not following links.
fn count_files(dir: &Path) -> u64 {
    match fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(Result::ok)
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() => count_files(&e.path()),
                Ok(_) => 1,
                Err(_) => 0,
            })
            .sum(),
        Err(_) => 0,
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(""))
}

/// Name for a new archive: a single file -> its stem, a single folder -> its name,
/// several items -> their common folder's name, else "Archive".
pub fn archive_stem(paths: &[PathBuf]) -> OsString {
    let fallback = || OsString::from("Archive");
    match paths {
        [one] if one.is_dir() => one.file_name().map(OsStr::to_owned).unwrap_or_else(fallback),
        [one] => output_stem(one).map(OsStr::to_owned).unwrap_or_else(fallback),
        many => {
            let parent = parent_dir(&many[0]);
            let same = many.iter().all(|p| parent_dir(p) == parent);
            let name = if same {
                parent.canonicalize().ok().and_then(|p| p.file_name().map(OsStr::to_owned))
            } else {
                None
            };
            name.unwrap_or_else(fallback)
        }
    }
}

/// The folder job's mirrored output folder (`options.into`), if any.
pub fn into_dir(spec: &JobSpec) -> Option<PathBuf> {
    spec.options.get("into").and_then(|v| serde_json::from_value::<WirePath>(v.clone()).ok()).map(|p| p.0)
}

type MakeOutput = dyn Fn(&Path) -> Result<Pending, OutputError>;

/// Where outputs go: `base` (the `output` setting: Downloads/Spindle or a chosen folder)
/// instead of next to the source when set; `fallback` (Downloads/Spindle) when that place
/// can't be written.
#[derive(Debug, Clone, Copy, Default)]
pub struct Out<'a> {
    pub base: Option<&'a Path>,
    pub fallback: Option<&'a Path>,
}

/// Reserve the job's output next to its source. `Ok(None)`: the job names nothing we can
/// place (unknown target, wrong input count, a tool): the worker refuses it with the right
/// code, writing nothing.
pub fn prepare(
    spec: &JobSpec,
    fallback: Option<&Path>,
    rules: PathRules,
) -> Result<Option<Pending>, OutputError> {
    prepare_in(spec, Out { base: None, fallback }, rules)
}

/// [`prepare`] with the output rule's base folder.
pub fn prepare_in(spec: &JobSpec, out: Out<'_>, rules: PathRules) -> Result<Option<Pending>, OutputError> {
    let into = into_dir(spec);
    let first = match spec.inputs.first() {
        Some(p) => p.0.as_path(),
        None => return Ok(None),
    };
    let make: Box<MakeOutput> = match spec.op {
        Op::Convert => {
            let (Some(to), [_]) =
                (spec.target.as_deref().and_then(Format::from_name), spec.inputs.as_slice())
            else {
                return Ok(None);
            };
            let Some(stem) = output_stem(first) else { return Ok(None) };
            let stem = stem.to_owned();
            // A workbook -> CSV may write a CSV per sheet: a staging folder named like a
            // folder conversion's output (`Name (CSV)`); one sheet is hoisted out as a file.
            if crate::ext_format(first).is_some_and(|from| writes_folder(from, to)) {
                let mut dir = stem;
                dir.push(format!(" ({})", to.ext().to_ascii_uppercase()));
                return finish(Box::new(move |d| Pending::dir(d, &dir, rules)), into, first, out);
            }
            Box::new(move |d| Pending::file(d, &stem, to.ext(), rules))
        }
        Op::Extract => {
            let [_] = spec.inputs.as_slice() else { return Ok(None) };
            let Some(stem) = output_stem(first) else { return Ok(None) };
            let stem = stem.to_owned();
            Box::new(move |d| Pending::dir(d, &stem, rules))
        }
        Op::Compress => {
            let Some(kind) = spec.target.as_deref().and_then(ArchiveKind::from_name) else { return Ok(None) };
            let paths: Vec<PathBuf> = spec.inputs.iter().map(|p| p.0.clone()).collect();
            let stem = archive_stem(&paths);
            Box::new(move |d| Pending::file(d, &stem, kind.ext(), rules))
        }
        Op::Tool => return Ok(None),
    };
    finish(make, into, first, out)
}

/// Place the output: in a folder job's output folder, the output rule's folder, or next to
/// the source (falling back to Downloads when that's unwritable).
fn finish(
    make: Box<MakeOutput>,
    into: Option<PathBuf>,
    first: &Path,
    out: Out<'_>,
) -> Result<Option<Pending>, OutputError> {
    let fallback = out.fallback;
    match into {
        // A folder job's output folder: the helper already chose a writable place.
        Some(d) => {
            fs::create_dir_all(&d)?;
            make(&d).map(Some)
        }
        None => match out.base.map_or_else(
            || make(parent_dir(first)),
            |b| {
                fs::create_dir_all(b)?;
                make(b)
            },
        ) {
            Err(e) if e.unwritable() && fallback.is_some() => {
                let fb = fallback.expect("checked");
                fs::create_dir_all(fb)?;
                make(fb).map(Some)
            }
            r => r.map(Some),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const R: PathRules = PathRules::UNIX;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    fn spec(op: Op, inputs: &[&Path], target: Option<&str>) -> JobSpec {
        JobSpec {
            op,
            inputs: inputs.iter().map(|p| p.to_path_buf().into()).collect(),
            target: target.map(str::to_owned),
            options: serde_json::Map::new(),
            tool: None,
            params: None,
        }
    }

    #[test]
    fn commit_renames_and_copies_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let out = Pending::file(tmp.path(), OsStr::new("a"), "jpg", R).unwrap();
        assert_eq!(names(tmp.path()), ["a.jpg.part"]);
        fs::write(out.part(), b"data").unwrap();
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let part = out.part().to_owned();
        let dest = out.commit(&part, Some(t)).unwrap();
        assert_eq!(dest, tmp.path().join("a.jpg"));
        assert_eq!(names(tmp.path()), ["a.jpg"]);
        assert_eq!(fs::read(&dest).unwrap(), b"data");
        assert_eq!(fs::metadata(&dest).unwrap().modified().unwrap(), t);
    }

    #[test]
    fn drop_without_commit_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let out = Pending::file(tmp.path(), OsStr::new("a"), "jpg", R).unwrap();
        fs::write(out.part(), b"half").unwrap();
        drop(out);
        assert!(names(tmp.path()).is_empty());
    }

    #[test]
    fn existing_outputs_and_parts_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a.jpg"), b"keep").unwrap();
        fs::write(tmp.path().join("a (1).jpg.part"), b"other job").unwrap();
        let out = Pending::file(tmp.path(), OsStr::new("a"), "jpg", R).unwrap();
        let part = out.part().to_owned();
        let dest = out.commit(&part, None).unwrap();
        assert_eq!(dest, tmp.path().join("a (2).jpg"));
        assert_eq!(fs::read(tmp.path().join("a.jpg")).unwrap(), b"keep");
    }

    #[test]
    fn name_taken_during_write_moves_to_next_free() {
        let tmp = tempfile::tempdir().unwrap();
        let out = Pending::file(tmp.path(), OsStr::new("a"), "jpg", R).unwrap();
        fs::write(tmp.path().join("a.jpg"), b"someone else").unwrap();
        let part = out.part().to_owned();
        let dest = out.commit(&part, None).unwrap();
        assert_eq!(dest, tmp.path().join("a (1).jpg"));
        assert_eq!(fs::read(tmp.path().join("a.jpg")).unwrap(), b"someone else");
    }

    #[test]
    fn reset_empties_the_part() {
        let tmp = tempfile::tempdir().unwrap();
        let f = Pending::file(tmp.path(), OsStr::new("a"), "jpg", R).unwrap();
        fs::write(f.part(), b"half").unwrap();
        f.reset().unwrap();
        assert_eq!(fs::read(f.part()).unwrap(), b"");
        let d = Pending::dir(tmp.path(), OsStr::new("x"), R).unwrap();
        fs::write(d.part().join("half"), b"x").unwrap();
        d.reset().unwrap();
        assert!(names(d.part()).is_empty());
    }

    #[test]
    fn dirs_commit_hoist_or_vanish() {
        let tmp = tempfile::tempdir().unwrap();
        let d = Pending::dir(tmp.path(), OsStr::new("stuff"), R).unwrap();
        fs::write(d.part().join("f.txt"), b"x").unwrap();
        let part = d.part().to_owned();
        let dest = d.commit(&part, None).unwrap();
        assert_eq!(dest, tmp.path().join("stuff"));
        assert!(dest.join("f.txt").exists());

        // Single item reported: placed directly, under a free name.
        let d = Pending::dir(tmp.path(), OsStr::new("stuff"), R).unwrap();
        assert_eq!(d.part(), tmp.path().join("stuff (1).part"));
        fs::create_dir(d.part().join("stuff")).unwrap();
        let item = d.part().join("stuff");
        let dest = d.commit(&item, None).unwrap();
        assert_eq!(dest, tmp.path().join("stuff (1)"));
        assert_eq!(names(tmp.path()), ["stuff", "stuff (1)"]);

        // Anything outside the staging folder is refused, and the staging goes.
        let d = Pending::dir(tmp.path(), OsStr::new("stuff"), R).unwrap();
        fs::write(d.part().join("partial"), b"x").unwrap();
        let e = d.commit(&tmp.path().join("stuff"), None).unwrap_err();
        assert!(matches!(e, OutputError::Unexpected(_)), "{e}");
        assert_eq!(names(tmp.path()), ["stuff", "stuff (1)"]);
    }

    #[test]
    fn cancelled_extraction_keeps_finished_files() {
        let tmp = tempfile::tempdir().unwrap();
        let d = Pending::dir(tmp.path(), OsStr::new("a"), R).unwrap();
        assert!(d.keep_finished().unwrap().is_none(), "nothing finished");
        assert!(names(tmp.path()).is_empty());

        let d = Pending::dir(tmp.path(), OsStr::new("a"), R).unwrap();
        fs::create_dir_all(d.part().join("top/sub")).unwrap();
        fs::write(d.part().join("top/sub/f"), b"x").unwrap();
        let (dest, n) = d.keep_finished().unwrap().unwrap();
        assert_eq!((dest, n), (tmp.path().join("top"), 1));

        let d = Pending::dir(tmp.path(), OsStr::new("a"), R).unwrap();
        fs::write(d.part().join("f1"), b"x").unwrap();
        fs::write(d.part().join("f2"), b"x").unwrap();
        let (dest, n) = d.keep_finished().unwrap().unwrap();
        assert_eq!((dest, n), (tmp.path().join("a"), 2));
    }

    #[test]
    fn prepare_by_op() {
        let tmp = tempfile::tempdir().unwrap();
        let png = tmp.path().join("a.png");
        fs::write(&png, b"").unwrap();
        let p = prepare(&spec(Op::Convert, &[&png], Some("jpg")), None, R).unwrap().unwrap();
        assert_eq!(p.part(), tmp.path().join("a.jpg.part"));
        let p2 = prepare(&spec(Op::Extract, &[&png], None), None, R).unwrap().unwrap();
        assert!(p2.is_dir() && p2.part() == tmp.path().join("a.part"));
        let p3 = prepare(&spec(Op::Compress, &[&png], Some("tar.zst")), None, R).unwrap().unwrap();
        assert_eq!(p3.part(), tmp.path().join("a.tar.zst.part"));
        for s in [
            spec(Op::Convert, &[&png], Some("nope")),
            spec(Op::Convert, &[&png, &png], Some("jpg")),
            spec(Op::Tool, &[&png], None),
            spec(Op::Compress, &[], Some("zip")),
        ] {
            assert!(prepare(&s, None, R).unwrap().is_none(), "{s:?}");
        }
        drop((p, p2, p3));
        assert_eq!(names(tmp.path()), ["a.png"]);

        let mut s = spec(Op::Convert, &[&png], Some("jpg"));
        let into = tmp.path().join("out/sub");
        s.options.insert("into".into(), serde_json::to_value(WirePath(into.clone())).unwrap());
        let p = prepare(&s, None, R).unwrap().unwrap();
        assert_eq!(p.part(), into.join("a.jpg.part"));
    }

    #[cfg(unix)]
    #[test]
    fn read_only_source_folder_falls_back() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let ro = tmp.path().join("ro");
        fs::create_dir(&ro).unwrap();
        let file = ro.join("notes.txt");
        fs::write(&file, b"hello").unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(ro.join("probe"), b"").is_ok() {
            eprintln!("skipped: running as root, the folder stays writable");
            return;
        }
        let s = spec(Op::Compress, &[&file], Some("zip"));
        let e = prepare(&s, None, R).unwrap_err();
        assert_eq!(e.code(), spindle_core::ErrorCode::IoError, "{e}");
        let fb = tmp.path().join("Downloads/Spindle");
        let p = prepare(&s, Some(&fb), R).unwrap().unwrap();
        assert_eq!(p.part(), fb.join("notes.zip.part"));
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn scratch_is_private_resettable_and_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("scratch");
        let s = Scratch::create(&base, "01J").unwrap();
        assert!(Scratch::create(&base, "01J").is_err(), "never shared between jobs");
        fs::write(s.path().join("tmp"), b"x").unwrap();
        s.reset().unwrap();
        assert!(names(s.path()).is_empty());
        drop(s);
        assert!(names(&base).is_empty());
    }

    #[test]
    fn archive_names() {
        let tmp = tempfile::tempdir().unwrap();
        let photos = tmp.path().join("Photos");
        fs::create_dir(&photos).unwrap();
        let (a, b) = (photos.join("a.jpg"), photos.join("b.jpg"));
        fs::write(&a, b"").unwrap();
        fs::write(&b, b"").unwrap();
        assert_eq!(archive_stem(std::slice::from_ref(&photos)), "Photos");
        assert_eq!(archive_stem(std::slice::from_ref(&a)), "a");
        assert_eq!(archive_stem(&[a.clone(), b]), "Photos");
        assert_eq!(archive_stem(&[a, tmp.path().join("other.txt")]), "Archive");
    }
}
