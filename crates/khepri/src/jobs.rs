//! One function per job kind: open + detect the input, check the matrix, run the engine,
//! commit the output. In phase 1 the CLI calls these directly; from phase 4 the engine part
//! runs inside the sandboxed worker.

use crate::output::{OutputError, PendingDir, PendingFile};
use khepri_core::format::DETECT_HEAD_LEN;
use khepri_core::matrix::{can_convert, can_extract};
use khepri_core::paths::output_stem;
use khepri_core::safety::Caps;
use khepri_core::{ArchiveKind, Detected, ErrorCode, Format, detect};
use khepri_engines::{self as engines, EngineError, Options, Progress};
use khepri_platform::{PATH_RULES, capabilities};
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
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
    let mut out = PendingFile::create(parent_dir(path), stem, target.ext(), PATH_RULES)?;
    let writer = Box::new(out.file().try_clone()?);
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

/// Extract into a new folder named after the archive, inside `into` (default: next to it).
/// Smart "extract here" (keep a single top folder) comes with the archive engine.
pub fn extract(path: &Path, into: Option<&Path>, progress: &mut dyn Progress) -> Result<Done, Failure> {
    let start = Instant::now();
    let mut input = open_input(path)?;
    if !can_extract(input.detected.format) {
        return Err(Failure::new(ErrorCode::UnsupportedFormat, "not an archive"));
    }
    let stem = output_stem(path).ok_or_else(|| Failure::new(ErrorCode::PathError, "no file name"))?;
    let dir = PendingDir::create(into.unwrap_or(parent_dir(path)), stem, PATH_RULES)?;
    let done = engines::extract(&mut input.file, input.detected, dir.path(), &Caps::default(), progress)?;
    let output = dir.commit()?;
    Ok(Done {
        output,
        method: done.method,
        in_bytes: input.meta.len(),
        out_bytes: done.bytes,
        duration: start.elapsed(),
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
    let mut in_bytes = 0;
    for p in paths {
        let meta = std::fs::symlink_metadata(p)
            .map_err(|e| Failure::new(io_code(&e), format!("{}: {e}", p.display())))?;
        in_bytes += if meta.is_file() { meta.len() } else { 0 };
    }
    let first = paths.first().ok_or_else(|| Failure::new(ErrorCode::PathError, "nothing to compress"))?;
    let mut out = PendingFile::create(parent_dir(first), &archive_stem(paths), kind.ext(), PATH_RULES)?;
    let outcome = engines::compress(paths, kind, out.file(), progress)?;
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
        assert_eq!(extract(&zip, None, &mut noop()).unwrap_err().code, ErrorCode::EngineMissing);
        assert_eq!(
            compress(std::slice::from_ref(&zip), ArchiveKind::TarZst, &mut noop()).unwrap_err().code,
            ErrorCode::EngineMissing
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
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
