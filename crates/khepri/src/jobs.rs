//! One function per job kind: open + detect the input, check the matrix, run the engine,
//! commit the output. In phase 1 the CLI calls these directly; from phase 4 the engine part
//! runs inside the sandboxed worker.

use crate::limit::LimitedOutput;
use crate::output::{OutputError, PendingDir, PendingFile};
use khepri_core::format::DETECT_HEAD_LEN;
use khepri_core::matrix::{can_convert, can_extract};
use khepri_core::paths::{free_path, output_stem};
use khepri_core::safety::Caps;
use khepri_core::space;
use khepri_core::{ArchiveKind, Detected, ErrorCode, Format, detect};
use khepri_engines::{self as engines, EngineError, ExtractOptions, Options, Progress};
use khepri_platform::{PATH_RULES, capabilities};
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A failed job: one error code (-> fixed sentence) plus detail for logs.
#[derive(Debug)]
pub struct Failure {
    pub code: ErrorCode,
    pub detail: String,
}

impl Failure {
    pub fn new(code: ErrorCode, detail: impl Into<String>) -> Self {
        Failure { code, detail: detail.into() }
    }
}

fn io_code(e: &io::Error) -> ErrorCode {
    match e.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => ErrorCode::OutOfSpace,
        io::ErrorKind::InvalidFilename => ErrorCode::PathError,
        _ => ErrorCode::IoError,
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::new(io_code(&e), e.to_string())
    }
}

impl From<OutputError> for Failure {
    fn from(e: OutputError) -> Self {
        match e {
            OutputError::Io(e) => e.into(),
            OutputError::Path(e) => Failure::new((&e).into(), e.to_string()),
        }
    }
}

impl From<khepri_core::paths::PathError> for Failure {
    fn from(e: khepri_core::paths::PathError) -> Self {
        Failure::new((&e).into(), e.to_string())
    }
}

impl From<EngineError> for Failure {
    fn from(e: EngineError) -> Self {
        Failure::new(e.code, e.detail)
    }
}

/// A finished job.
#[derive(Debug)]
pub struct Done {
    pub output: PathBuf,
    pub method: String,
    pub in_bytes: u64,
    pub out_bytes: u64,
    pub duration: Duration,
}

/// An input opened and detected by content.
pub struct Opened {
    pub file: File,
    pub meta: Metadata,
    pub detected: Detected,
}

pub fn open_input(path: &Path) -> Result<Opened, Failure> {
    let mut file = File::open(path).map_err(|e| Failure::new(io_code(&e), format!("open: {e}")))?;
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(Failure::new(ErrorCode::UnsupportedFormat, "folders are not supported here yet"));
    }
    let mut head = Vec::with_capacity(DETECT_HEAD_LEN);
    (&mut file).take(DETECT_HEAD_LEN as u64).read_to_end(&mut head)?;
    file.rewind()?;
    let detected = detect(&head, path.file_name())
        .ok_or_else(|| Failure::new(ErrorCode::UnsupportedFormat, "unrecognised file type"))?;
    Ok(Opened { file, meta, detected })
}

/// Free space of the volume holding `dir`. Debug builds honour `KHEPRI_FAKE_FREE_SPACE`
/// (bytes) so tests can exercise `out_of_space` without filling a disk.
fn free_space(dir: &Path) -> Option<u64> {
    #[cfg(debug_assertions)]
    if let Some(v) = std::env::var_os("KHEPRI_FAKE_FREE_SPACE").and_then(|v| v.to_str()?.parse().ok()) {
        return Some(v);
    }
    khepri_platform::free_space(dir)
}

/// Space promised to jobs running now (parallel batches). One ledger for the process:
/// outputs usually share a volume, and over-counting across volumes is only conservative.
static LEDGER: Mutex<space::Reservations> = Mutex::new(space::Reservations::new());

/// A reservation in [`LEDGER`], released when the job ends (any outcome).
pub struct Reserved(u64);

impl Drop for Reserved {
    fn drop(&mut self) {
        LEDGER.lock().unwrap_or_else(|p| p.into_inner()).release(self.0);
    }
}

/// Pre-flight check (estimate + 1 GB margin, minus what running jobs reserved). Returns the
/// hard write limit for the engine (`None` when the OS can't report free space) and the
/// reservation to hold for the job's duration.
fn preflight(dir: &Path, job: space::Job) -> Result<(Option<u64>, Reserved), Failure> {
    let Some(free) = free_space(dir) else { return Ok((None, Reserved(0))) };
    let need = space::estimate(job);
    let mut ledger = LEDGER.lock().unwrap_or_else(|p| p.into_inner());
    let others = ledger.reserved();
    ledger.reserve(need, free).map_err(|e| Failure::new(ErrorCode::OutOfSpace, e.to_string()))?;
    Ok((Some(space::write_limit(free.saturating_sub(others))), Reserved(need)))
}

/// Total size of files under `p` (not following links).
fn tree_size(p: &Path) -> u64 {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => std::fs::read_dir(p)
            .map(|rd| rd.filter_map(Result::ok).map(|e| tree_size(&e.path())).sum())
            .unwrap_or(0),
        Ok(m) if m.is_file() => m.len(),
        _ => 0,
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(""))
}

pub fn convert(path: &Path, target: Format, progress: &mut dyn Progress) -> Result<Done, Failure> {
    let start = Instant::now();
    let input = open_input(path)?;
    let from = input.detected.format;
    if from == target {
        return Err(Failure::new(ErrorCode::UnsupportedFormat, format!("already {}", target.ext())));
    }
    if !can_convert(input.detected, target, capabilities()) {
        return Err(Failure::new(
            ErrorCode::UnsupportedFormat,
            format!("{} -> {}", from.ext(), target.ext()),
        ));
    }
    let stem = output_stem(path).ok_or_else(|| Failure::new(ErrorCode::PathError, "no file name"))?;
    let job = space::Job::Convert { from, to: target, in_bytes: input.meta.len() };
    let (limit, _reserved) = preflight(parent_dir(path), job)?;
    let mut out = PendingFile::create(parent_dir(path), stem, target.ext(), PATH_RULES)?;
    let writer = Box::new(LimitedOutput::new(out.file().try_clone()?, limit.unwrap_or(u64::MAX))?);
    let outcome =
        engines::convert(Box::new(input.file), input.detected, target, &Options::new(), writer, progress)?;
    let out_bytes = out.file().metadata()?.len();
    let output = out.commit(input.meta.modified().ok())?;
    Ok(Done {
        output,
        method: outcome.method,
        in_bytes: input.meta.len(),
        out_bytes,
        duration: start.elapsed(),
    })
}

/// How to place extracted files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractMode {
    /// "Extract here": a single top-level folder (or a bare compressed file) is placed
    /// directly; anything else goes into a new folder named after the archive.
    Smart,
    /// Always a new folder named after the archive.
    Folder,
}

/// Move the only item in `staging` out to `dir`, under a free name. Returns its new path.
fn hoist(staging: &Path, item: &Path, dir: &Path) -> Result<PathBuf, Failure> {
    let name = item.file_name().ok_or_else(|| Failure::new(ErrorCode::PathError, "no file name"))?;
    let (stem, ext) = if item.is_dir() {
        (name.to_owned(), String::new())
    } else {
        let p = Path::new(name);
        let ext = p.extension().and_then(OsStr::to_str).unwrap_or("").to_owned();
        let stem = if ext.is_empty() { name.to_owned() } else { p.file_stem().unwrap_or(name).to_owned() };
        (stem, ext)
    };
    let dest = free_path(dir, &stem, &ext, PATH_RULES, |p| std::fs::symlink_metadata(p).is_ok())?;
    std::fs::rename(item, &dest)?;
    debug_assert!(std::fs::read_dir(staging).map(|mut d| d.next().is_none()).unwrap_or(true));
    Ok(dest)
}

/// Extract next to the archive (or into `into`).
/// Files (not folders) under `dir`.
fn count_files(dir: &Path) -> u64 {
    match std::fs::read_dir(dir) {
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

/// Extract next to the archive (or into `into`). With `cancel` set mid-way, the files already
/// written are kept (placed like a finished extraction) and the job fails with `cancelled`.
pub fn extract(
    path: &Path,
    into: Option<&Path>,
    mode: ExtractMode,
    password: Option<&str>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    progress: &mut dyn Progress,
) -> Result<Done, Failure> {
    let start = Instant::now();
    let input = open_input(path)?;
    if !can_extract(input.detected.format) {
        return Err(Failure::new(ErrorCode::UnsupportedFormat, "not an archive"));
    }
    let stem = output_stem(path).ok_or_else(|| Failure::new(ErrorCode::PathError, "no file name"))?;
    let dir = into.unwrap_or(parent_dir(path));
    // Declared size is checked by the engine (ZIP/ISO headers); here: 3x the archive.
    let (disk_limit, _reserved) =
        preflight(dir, space::Job::Extract { in_bytes: input.meta.len(), declared: None })?;
    let staging = PendingDir::create(dir, stem, PATH_RULES)?;
    let opts = ExtractOptions {
        caps: Caps::default(),
        rules: PATH_RULES,
        raw_name: stem,
        password,
        disk_limit,
        cancel,
    };
    let result = engines::extract(Box::new(input.file), input.detected, staging.path(), &opts, progress);
    let (raw, method, bytes) = match result {
        Ok(done) => (done.raw, done.method, done.bytes),
        Err(e) if e.code == ErrorCode::Cancelled => {
            let kept = count_files(staging.path());
            if kept == 0 {
                return Err(Failure::new(ErrorCode::Cancelled, "cancelled before any file was finished"));
            }
            let out = place(staging, mode, false, dir)?;
            return Err(Failure::new(
                ErrorCode::Cancelled,
                format!("kept {kept} finished files in {}", out.display()),
            ));
        }
        Err(e) => return Err(e.into()),
    };
    let output = place(staging, mode, raw, dir)?;
    Ok(Done { output, method, in_bytes: input.meta.len(), out_bytes: bytes, duration: start.elapsed() })
}

/// Move extracted files into place: a single top folder (or a bare compressed file) directly
/// in smart mode, else the archive-named folder.
fn place(staging: PendingDir, mode: ExtractMode, raw: bool, dir: &Path) -> Result<PathBuf, Failure> {
    let top: Vec<PathBuf> =
        std::fs::read_dir(staging.path())?.map(|e| e.map(|e| e.path())).collect::<Result<_, _>>()?;
    Ok(match (mode, top.as_slice()) {
        (ExtractMode::Smart, [only]) if raw || only.is_dir() => hoist(staging.path(), only, dir)?,
        _ => staging.commit()?,
    })
}

/// Name for a new archive: a single file -> its stem, a single folder -> its name,
/// several items -> their common folder's name, else "Archive".
fn archive_stem(paths: &[PathBuf]) -> OsString {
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

pub fn compress(paths: &[PathBuf], kind: ArchiveKind, progress: &mut dyn Progress) -> Result<Done, Failure> {
    let start = Instant::now();
    for p in paths {
        std::fs::symlink_metadata(p)
            .map_err(|e| Failure::new(io_code(&e), format!("{}: {e}", p.display())))?;
    }
    let in_bytes: u64 = paths.iter().map(|p| tree_size(p)).sum();
    let first = paths.first().ok_or_else(|| Failure::new(ErrorCode::PathError, "nothing to compress"))?;
    let (limit, _reserved) = preflight(parent_dir(first), space::Job::Compress { total: in_bytes })?;
    let mut out = PendingFile::create(parent_dir(first), &archive_stem(paths), kind.ext(), PATH_RULES)?;
    let writer = Box::new(LimitedOutput::new(out.file().try_clone()?, limit.unwrap_or(u64::MAX))?);
    let outcome = engines::compress(paths, kind, writer, progress)?;
    let out_bytes = out.file().metadata()?.len();
    let output = out.commit(None)?;
    Ok(Done { output, method: outcome.method, in_bytes, out_bytes, duration: start.elapsed() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn noop() -> impl FnMut(f32) {
        |_| {}
    }

    #[test]
    fn convert_reports_codes_and_leaves_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        let png = tmp.path().join("a.png");
        fs::write(&png, b"\x89PNG\r\n\x1a\n rest").unwrap();
        let txt = tmp.path().join("b.dat");
        fs::write(&txt, b"no magic here").unwrap();

        // Fake PNG: real engine runs and refuses it; the .part must be gone.
        let e = convert(&png, Format::Jpeg, &mut noop()).unwrap_err();
        assert_eq!(e.code, ErrorCode::CorruptFile);
        let e = convert(&png, Format::Mp4, &mut noop()).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedFormat);
        let e = convert(&png, Format::Png, &mut noop()).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedFormat);
        let e = convert(&txt, Format::Jpeg, &mut noop()).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedFormat);
        let e = convert(&tmp.path().join("missing.png"), Format::Jpeg, &mut noop()).unwrap_err();
        assert_eq!(e.code, ErrorCode::IoError);
        let e = convert(tmp.path(), Format::Jpeg, &mut noop()).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedFormat);

        let mut left: Vec<_> = fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["a.png", "b.dat"], "failed jobs leave no output or .part");
    }

    #[test]
    fn extract_and_compress_clean_up() {
        let tmp = tempfile::tempdir().unwrap();
        let zip = tmp.path().join("x.zip");
        fs::write(&zip, b"PK\x03\x04 rest").unwrap();
        let e = extract(&zip, None, ExtractMode::Smart, None, None, &mut noop()).unwrap_err();
        assert_eq!(e.code, ErrorCode::CorruptFile);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1, "failed extraction leaves nothing");
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn smart_extract_places_output_like_a_file_manager() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::create_dir_all(src.join("project/inner")).unwrap();
        fs::write(src.join("project/inner/f.txt"), "x").unwrap();
        fs::write(src.join("loose.txt"), "y").unwrap();
        let out = tmp.path().join("out");
        fs::create_dir(&out).unwrap();

        // One top folder -> kept as is.
        let one = compress(&[src.join("project")], ArchiveKind::Zip, &mut noop()).unwrap().output;
        let d = extract(&one, Some(&out), ExtractMode::Smart, None, None, &mut noop()).unwrap();
        assert_eq!(d.output, out.join("project"));
        assert!(out.join("project/inner/f.txt").is_file());
        // Again: the name is taken, so "project (1)".
        let d = extract(&one, Some(&out), ExtractMode::Smart, None, None, &mut noop()).unwrap();
        assert_eq!(d.output, out.join("project (1)"));

        // Several top items -> new folder named after the archive.
        let many = compress(&[src.join("project"), src.join("loose.txt")], ArchiveKind::TarZst, &mut noop())
            .unwrap()
            .output;
        let d = extract(&many, Some(&out), ExtractMode::Smart, None, None, &mut noop()).unwrap();
        assert_eq!(d.output, out.join("src"));
        assert_eq!(names(&d.output), ["loose.txt", "project"]);

        // --folder: always a folder named after the archive.
        let d = extract(&one, Some(&out), ExtractMode::Folder, None, None, &mut noop()).unwrap();
        assert_eq!(d.output, out.join("project (2)"));
        assert_eq!(names(&d.output), ["project"]);
        assert!(!names(&out).iter().any(|n| n.ends_with(".part")), "no staging left: {:?}", names(&out));
    }

    #[test]
    fn bare_gz_extracts_to_the_inner_file() {
        let tmp = tempfile::tempdir().unwrap();
        // gzip, one stored block, of "hello"
        let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff, 1, 5, 0, 0xfa, 0xff];
        gz.extend_from_slice(b"hello");
        gz.extend_from_slice(&0x3610a686u32.to_le_bytes());
        gz.extend_from_slice(&5u32.to_le_bytes());
        let path = tmp.path().join("notes.txt.gz");
        fs::write(&path, gz).unwrap();
        let d = extract(&path, None, ExtractMode::Smart, None, None, &mut noop()).unwrap();
        assert_eq!(d.output, tmp.path().join("notes.txt"));
        assert_eq!(fs::read(&d.output).unwrap(), b"hello");
    }

    #[test]
    fn refused_extraction_leaves_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        // tar with "../evil.txt"
        let mut h = [0u8; 512];
        h[..11].copy_from_slice(b"../evil.txt");
        h[100..107].copy_from_slice(b"0000644");
        h[124..135].copy_from_slice(b"00000000001");
        h[156] = b'0';
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|b| *b as u32).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        let mut t = h.to_vec();
        t.extend_from_slice(b"x");
        t.resize(512 * 4, 0);
        let dir = tmp.path().join("in");
        fs::create_dir(&dir).unwrap();
        let path = dir.join("bad.tar");
        fs::write(&path, t).unwrap();
        let e = extract(&path, None, ExtractMode::Smart, None, None, &mut noop()).unwrap_err();
        assert_eq!(e.code, ErrorCode::SafetyRefused, "{}", e.detail);
        assert_eq!(names(&dir), ["bad.tar"]);
        assert_eq!(names(tmp.path()), ["in"]);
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
