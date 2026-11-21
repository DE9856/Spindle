//! Output files: written as `<out>.part`, renamed into place only on success.
//! Dropping an uncommitted output deletes the `.part`, so a failure leaves nothing behind.

use khepri_core::PathRules;
use khepri_core::paths::{PathError, free_path, part_path};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

/// Called with every `.part` file / staging folder as soon as it exists (worker mode reports
/// them to the helper, which deletes them if the worker is killed or crashes).
type PartialHook = Box<dyn Fn(&Path) + Send + Sync>;
static PARTIAL_HOOK: OnceLock<PartialHook> = OnceLock::new();

pub fn on_partial(f: impl Fn(&Path) + Send + Sync + 'static) {
    let _ = PARTIAL_HOOK.set(Box::new(f));
}

fn announce(p: &Path) {
    if let Some(h) = PARTIAL_HOOK.get() {
        h(p);
    }
}

/// How often to retry when another process grabs our name between check and create.
const RACE_RETRIES: usize = 16;

#[derive(Debug)]
pub enum OutputError {
    Path(PathError),
    Io(io::Error),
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

/// Taken = something exists at the path (not following links) or at its `.part`.
fn taken(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok() || fs::symlink_metadata(part_path(p)).is_ok()
}

/// A name slot: `dir/stem[ (n)][.ext]`.
#[derive(Debug, Clone)]
struct Slot {
    dir: PathBuf,
    stem: OsString,
    ext: String,
    rules: PathRules,
}

impl Slot {
    fn pick(&self) -> Result<PathBuf, PathError> {
        free_path(&self.dir, &self.stem, &self.ext, self.rules, taken)
    }

    /// Reserve a free name by creating its `.part` with `create`; retries on races.
    fn reserve<T>(&self, create: impl Fn(&Path) -> io::Result<T>) -> Result<(PathBuf, T), OutputError> {
        for _ in 0..RACE_RETRIES {
            let final_path = self.pick()?;
            match create(&part_path(&final_path)) {
                Ok(t) => return Ok((final_path, t)),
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
                        fs::remove_file(part)?;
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
                fs::rename(part, &dest)?;
                return Ok(dest);
            }
            dest = self.pick()?;
        }
        Err(PathError::NoFreeName.into())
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

/// A single output file being written.
#[derive(Debug)]
pub struct PendingFile {
    slot: Slot,
    final_path: PathBuf,
    part: PathBuf,
    file: Option<File>,
}

impl PendingFile {
    /// Reserve `dir/stem.ext` (or `stem (n).ext`) and open its `.part` for writing.
    pub fn create(dir: &Path, stem: &OsStr, ext: &str, rules: PathRules) -> Result<Self, OutputError> {
        let slot = Slot { dir: dir.to_path_buf(), stem: stem.to_owned(), ext: ext.to_owned(), rules };
        let (final_path, file) =
            slot.reserve(|p| OpenOptions::new().read(true).write(true).create_new(true).open(p))?;
        let part = part_path(&final_path);
        announce(&part);
        Ok(PendingFile { part, slot, final_path, file: Some(file) })
    }

    pub fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("file is present until commit")
    }

    /// Flush to disk, copy `mtime`, and rename into place. Returns the final path.
    pub fn commit(mut self, mtime: Option<SystemTime>) -> Result<PathBuf, OutputError> {
        let file = self.file.take().expect("commit once");
        if let Some(t) = mtime {
            file.set_modified(t)?;
        }
        // Flush data before the rename, so the final name never points at a partial file
        // after a power cut (user decision 2026-11-21: durability over ~0.5 s/GB).
        file.sync_all()?;
        drop(file); // Windows can't rename an open file
        let dest = self.slot.commit(&self.part, &self.final_path, true)?;
        self.part.clear(); // committed: nothing to clean up
        sync_dir(&self.slot.dir);
        Ok(dest)
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.part.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.part);
        }
    }
}

/// An output folder being filled (extraction).
#[derive(Debug)]
pub struct PendingDir {
    slot: Slot,
    final_path: PathBuf,
    part: PathBuf,
}

impl PendingDir {
    /// Reserve `dir/stem` (or `stem (n)`) and create an empty `stem.part` folder.
    pub fn create(dir: &Path, stem: &OsStr, rules: PathRules) -> Result<Self, OutputError> {
        let slot = Slot { dir: dir.to_path_buf(), stem: stem.to_owned(), ext: String::new(), rules };
        // create_dir (not _all) fails if it exists, so we only ever delete a folder we made.
        let (final_path, ()) = slot.reserve(|p: &Path| fs::create_dir(p))?;
        let part = part_path(&final_path);
        announce(&part);
        Ok(PendingDir { part, slot, final_path })
    }

    /// The folder to write into.
    pub fn path(&self) -> &Path {
        &self.part
    }

    pub fn commit(mut self) -> Result<PathBuf, OutputError> {
        // Extracted files: one filesystem flush instead of an fsync per file.
        khepri_platform::sync_filesystem(&self.part);
        let dest = self.slot.commit(&self.part, &self.final_path, false)?;
        self.part.clear();
        sync_dir(&self.slot.dir);
        Ok(dest)
    }
}

impl Drop for PendingDir {
    fn drop(&mut self) {
        if !self.part.as_os_str().is_empty() {
            // Does not follow symlinks inside the folder.
            let _ = fs::remove_dir_all(&self.part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    const R: PathRules = PathRules::UNIX;

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        v.sort();
        v
    }

    #[test]
    fn commit_renames_and_copies_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let mut out = PendingFile::create(tmp.path(), OsStr::new("a"), "jpg", R).unwrap();
        assert_eq!(names(tmp.path()), ["a.jpg.part"]);
        out.file().write_all(b"data").unwrap();
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let dest = out.commit(Some(t)).unwrap();
        assert_eq!(dest, tmp.path().join("a.jpg"));
        assert_eq!(names(tmp.path()), ["a.jpg"]);
        assert_eq!(fs::read(&dest).unwrap(), b"data");
        assert_eq!(fs::metadata(&dest).unwrap().modified().unwrap(), t);
    }

    #[test]
    fn drop_without_commit_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let mut out = PendingFile::create(tmp.path(), OsStr::new("a"), "jpg", R).unwrap();
        out.file().write_all(b"half").unwrap();
        drop(out);
        assert!(names(tmp.path()).is_empty());
    }

    #[test]
    fn existing_outputs_and_parts_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a.jpg"), b"keep").unwrap();
        fs::write(tmp.path().join("a (1).jpg.part"), b"other job").unwrap();
        let dest = PendingFile::create(tmp.path(), OsStr::new("a"), "jpg", R).unwrap().commit(None).unwrap();
        assert_eq!(dest, tmp.path().join("a (2).jpg"));
        assert_eq!(fs::read(tmp.path().join("a.jpg")).unwrap(), b"keep");
    }

    #[test]
    fn name_taken_during_write_moves_to_next_free() {
        let tmp = tempfile::tempdir().unwrap();
        let out = PendingFile::create(tmp.path(), OsStr::new("a"), "jpg", R).unwrap();
        fs::write(tmp.path().join("a.jpg"), b"someone else").unwrap();
        let dest = out.commit(None).unwrap();
        assert_eq!(dest, tmp.path().join("a (1).jpg"));
        assert_eq!(fs::read(tmp.path().join("a.jpg")).unwrap(), b"someone else");
    }

    #[test]
    fn dirs_commit_or_vanish() {
        let tmp = tempfile::tempdir().unwrap();
        let d = PendingDir::create(tmp.path(), OsStr::new("stuff"), R).unwrap();
        fs::write(d.path().join("f.txt"), b"x").unwrap();
        let dest = d.commit().unwrap();
        assert_eq!(dest, tmp.path().join("stuff"));
        assert!(dest.join("f.txt").exists());

        let d = PendingDir::create(tmp.path(), OsStr::new("stuff"), R).unwrap();
        assert_eq!(d.path(), tmp.path().join("stuff (1).part"));
        fs::write(d.path().join("partial"), b"x").unwrap();
        drop(d);
        assert_eq!(names(tmp.path()), ["stuff"]);
    }
}
