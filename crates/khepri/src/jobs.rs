//! One function per job kind, run inside the worker: open + detect the input, check the
//! matrix, run the engine into the output the helper reserved (`options.output`: an empty
//! `.part` file or staging folder). The helper picks names and commits outputs
//! (`khepri_helper::output`), so the worker never creates, renames or deletes anything
//! outside that `.part` (Phase 4 sandbox).

use crate::limit::LimitedOutput;
use khepri_core::format::DETECT_HEAD_LEN;
use khepri_core::matrix::{can_convert, can_extract};
use khepri_core::safety::Caps;
use khepri_core::space;
use khepri_core::{ArchiveKind, Detected, ErrorCode, Format, detect};
use khepri_engines::{self as engines, EngineError, ExtractOptions, Options, Progress};
use khepri_platform::{PATH_RULES, capabilities};
use std::fs::{File, Metadata, OpenOptions};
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
    /// A GPU encoder that failed during this job (the output was made on the CPU).
    pub gpu_failed: Option<String>,
}

/// An input opened and detected by content.
pub struct Opened {
    pub file: File,
    pub meta: Metadata,
    pub detected: Detected,
}

pub fn open_input(path: &Path) -> Result<Opened, Failure> {
    let folder = || Failure::new(ErrorCode::UnsupportedFormat, "folders are not supported here yet");
    // Windows can't open a folder as a file (access denied): check first, like Linux sees it.
    if path.is_dir() {
        return Err(folder());
    }
    let mut file = File::open(path).map_err(|e| Failure::new(io_code(&e), format!("open: {e}")))?;
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(folder());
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

/// Open the helper's empty `.part` file for writing (never creates one).
fn open_part(part: &Path) -> Result<File, Failure> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(part)
        .map_err(|e| Failure::new(io_code(&e), format!("output {}: {e}", part.display())))?;
    f.set_len(0)?;
    Ok(f)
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

/// What the helper adds to every job from the settings.
#[derive(Debug, Clone, Default)]
pub struct JobEnv {
    pub caps: Caps,
    /// Engine options from the job (`gpu_encoder` the helper picked, `reencode`).
    pub engine: Options,
}

fn parent_dir(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new(""))
}

/// Convert `path` into the `.part` file `out`.
pub fn convert(
    path: &Path,
    target: Format,
    out: &Path,
    env: &JobEnv,
    progress: &mut dyn Progress,
) -> Result<Done, Failure> {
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
    let file = open_part(out)?;
    let job = space::Job::Convert { from, to: target, in_bytes: input.meta.len() };
    let (limit, _reserved) = preflight(parent_dir(out), job)?;
    let limit = limit.unwrap_or(u64::MAX);
    let mut options = env.engine.clone();
    let (in_bytes, detected) = (input.meta.len(), input.detected);
    let writer = Box::new(LimitedOutput::new(file.try_clone()?, limit)?);
    let outcome = match engines::convert(Box::new(input.file), detected, target, &options, writer, progress) {
        Ok(o) => o,
        // The GPU encoder failed part-way (CLAUDE.md: retry once on the CPU): start over
        // with an empty output and no GPU.
        Err(e) if e.gpu_failed.is_some() => {
            let failed = e.gpu_failed.clone();
            file.set_len(0)?;
            options.insert("gpu_encoder".into(), "none".into());
            let input = open_input(path)?;
            let writer = Box::new(LimitedOutput::new(file.try_clone()?, limit)?);
            let mut o = engines::convert(Box::new(input.file), detected, target, &options, writer, progress)?;
            o.method = format!("{} (GPU failed mid-way: {})", o.method, e.detail);
            o.gpu_failed = failed;
            o
        }
        Err(e) => return Err(e.into()),
    };
    let out_bytes = file.metadata()?.len();
    Ok(Done {
        output: out.to_path_buf(),
        method: outcome.method,
        in_bytes,
        out_bytes,
        duration: start.elapsed(),
        gpu_failed: outcome.gpu_failed,
    })
}

/// What converting the video at `path` to `target` will take (`options.probe_only`): opens
/// and probes the file, writes nothing.
pub fn plan(path: &Path, target: Format, env: &JobEnv) -> Result<engines::video::Plan, Failure> {
    let input = open_input(path)?;
    if !can_convert(input.detected, target, capabilities()) {
        return Err(Failure::new(
            ErrorCode::UnsupportedFormat,
            format!("{} -> {}", input.detected.format.ext(), target.ext()),
        ));
    }
    let bytes = input.meta.len();
    Ok(engines::video::plan_conversion(Box::new(input.file), input.detected, target, &env.engine, bytes)?)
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

/// Extract into the staging folder `staging`. `done.output` tells the helper how to place it:
/// the staging folder itself (kept under the archive's name), or the one item in it to put
/// directly in the output folder (smart mode: a single top folder, or a bare compressed file).
/// With `cancel` set mid-way the job fails with `cancelled`; the helper keeps the files
/// already finished.
pub fn extract(
    path: &Path,
    staging: &Path,
    mode: ExtractMode,
    password: Option<&str>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    env: &JobEnv,
    progress: &mut dyn Progress,
) -> Result<Done, Failure> {
    let start = Instant::now();
    let input = open_input(path)?;
    if !can_extract(input.detected.format) {
        return Err(Failure::new(ErrorCode::UnsupportedFormat, "not an archive"));
    }
    let stem = khepri_core::paths::output_stem(path)
        .ok_or_else(|| Failure::new(ErrorCode::PathError, "no file name"))?;
    // Declared size is checked by the engine (ZIP/ISO headers); here: 3x the archive.
    let (disk_limit, _reserved) =
        preflight(parent_dir(staging), space::Job::Extract { in_bytes: input.meta.len(), declared: None })?;
    let opts =
        ExtractOptions { caps: env.caps, rules: PATH_RULES, raw_name: stem, password, disk_limit, cancel };
    let result = engines::extract(Box::new(input.file), input.detected, staging, &opts, progress);
    let (raw, method, bytes) = match result {
        Ok(done) => (done.raw, done.method, done.bytes),
        Err(e) if e.code == ErrorCode::Cancelled => {
            khepri_platform::propagate_zone(path, staging);
            let kept = count_files(staging);
            return Err(Failure::new(ErrorCode::Cancelled, format!("cancelled with {kept} files finished")));
        }
        Err(e) => return Err(e.into()),
    };
    khepri_platform::propagate_zone(path, staging);
    let top: Vec<PathBuf> =
        std::fs::read_dir(staging)?.map(|e| e.map(|e| e.path())).collect::<Result<_, _>>()?;
    let output = match (mode, top.as_slice()) {
        (ExtractMode::Smart, [only]) if raw || only.is_dir() => only.clone(),
        _ => staging.to_path_buf(),
    };
    Ok(Done {
        output,
        method,
        in_bytes: input.meta.len(),
        out_bytes: bytes,
        duration: start.elapsed(),
        gpu_failed: None,
    })
}

/// Compress `paths` into the `.part` file `out`.
pub fn compress(
    paths: &[PathBuf],
    kind: ArchiveKind,
    out: &Path,
    progress: &mut dyn Progress,
) -> Result<Done, Failure> {
    let start = Instant::now();
    for p in paths {
        std::fs::symlink_metadata(p)
            .map_err(|e| Failure::new(io_code(&e), format!("{}: {e}", p.display())))?;
    }
    if paths.is_empty() {
        return Err(Failure::new(ErrorCode::PathError, "nothing to compress"));
    }
    let in_bytes: u64 = paths.iter().map(|p| tree_size(p)).sum();
    let file = open_part(out)?;
    let (limit, _reserved) = preflight(parent_dir(out), space::Job::Compress { total: in_bytes })?;
    let writer = Box::new(LimitedOutput::new(file.try_clone()?, limit.unwrap_or(u64::MAX))?);
    let outcome = engines::compress(paths, kind, writer, progress)?;
    let out_bytes = file.metadata()?.len();
    Ok(Done {
        output: out.to_path_buf(),
        method: outcome.method,
        in_bytes,
        out_bytes,
        duration: start.elapsed(),
        gpu_failed: None,
    })
}

#[cfg(test)]
mod tests {
    //! The worker functions, run between the helper's prepare and commit as a real job is.
    use super::*;
    use khepri_core::protocol::{JobSpec, Op, WirePath};
    use khepri_helper::output::{Pending, prepare};
    use std::fs;

    fn noop() -> impl FnMut(f32) {
        |_| {}
    }

    fn spec(op: Op, inputs: &[&Path], target: Option<&str>, into: Option<&Path>) -> JobSpec {
        let mut s = JobSpec {
            op,
            inputs: inputs.iter().map(|p| p.to_path_buf().into()).collect(),
            target: target.map(str::to_owned),
            options: serde_json::Map::new(),
            tool: None,
            params: None,
        };
        if let Some(d) = into {
            s.options.insert("into".into(), serde_json::to_value(WirePath(d.to_owned())).unwrap());
        }
        s
    }

    fn finish(p: Pending, r: Result<Done, Failure>) -> Result<PathBuf, Failure> {
        let done = r?;
        p.commit(&done.output, None).map_err(|e| Failure::new(e.code(), e.to_string()))
    }

    fn convert_job(path: &Path, to: Format) -> Result<PathBuf, Failure> {
        let p =
            prepare(&spec(Op::Convert, &[path], Some(to.ext()), None), None, PATH_RULES).unwrap().unwrap();
        let r = convert(path, to, p.part(), &JobEnv::default(), &mut noop());
        finish(p, r)
    }

    fn extract_job(path: &Path, into: Option<&Path>, mode: ExtractMode) -> Result<PathBuf, Failure> {
        let p = prepare(&spec(Op::Extract, &[path], None, into), None, PATH_RULES).unwrap().unwrap();
        let r = extract(path, p.part(), mode, None, None, &JobEnv::default(), &mut noop());
        finish(p, r)
    }

    fn compress_job(paths: &[PathBuf], kind: ArchiveKind) -> Result<PathBuf, Failure> {
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let p =
            prepare(&spec(Op::Compress, &refs, Some(kind.ext()), None), None, PATH_RULES).unwrap().unwrap();
        let r = compress(paths, kind, p.part(), &mut noop());
        finish(p, r)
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
    fn convert_reports_codes_and_leaves_no_files() {
        let tmp = tempfile::tempdir().unwrap();
        let png = tmp.path().join("a.png");
        fs::write(&png, b"\x89PNG\r\n\x1a\n rest").unwrap();
        let txt = tmp.path().join("b.dat");
        fs::write(&txt, b"no magic here").unwrap();

        // Fake PNG: real engine runs and refuses it; the .part must be gone.
        assert_eq!(convert_job(&png, Format::Jpeg).unwrap_err().code, ErrorCode::CorruptFile);
        assert_eq!(convert_job(&png, Format::Mp4).unwrap_err().code, ErrorCode::UnsupportedFormat);
        assert_eq!(convert_job(&png, Format::Png).unwrap_err().code, ErrorCode::UnsupportedFormat);
        assert_eq!(convert_job(&txt, Format::Jpeg).unwrap_err().code, ErrorCode::UnsupportedFormat);
        let missing = tmp.path().join("missing.png");
        assert_eq!(convert_job(&missing, Format::Jpeg).unwrap_err().code, ErrorCode::IoError);
        let out = tmp.path().join("out.part");
        let e = convert(tmp.path(), Format::Jpeg, &out, &JobEnv::default(), &mut noop()).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedFormat);

        assert_eq!(names(tmp.path()), ["a.png", "b.dat"], "failed jobs leave no output or .part");
    }

    #[test]
    fn worker_never_creates_its_output() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("a.txt");
        fs::write(&src, b"x").unwrap();
        let e = compress(
            std::slice::from_ref(&src),
            ArchiveKind::Zip,
            &tmp.path().join("a.zip.part"),
            &mut noop(),
        )
        .unwrap_err();
        assert_eq!(e.code, ErrorCode::IoError, "{}", e.detail);
        assert_eq!(names(tmp.path()), ["a.txt"]);
    }

    #[test]
    fn extract_and_compress_clean_up() {
        let tmp = tempfile::tempdir().unwrap();
        let zip = tmp.path().join("x.zip");
        fs::write(&zip, b"PK\x03\x04 rest").unwrap();
        let e = extract_job(&zip, None, ExtractMode::Smart).unwrap_err();
        assert_eq!(e.code, ErrorCode::CorruptFile);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1, "failed extraction leaves nothing");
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
        let one = compress_job(&[src.join("project")], ArchiveKind::Zip).unwrap();
        let d = extract_job(&one, Some(&out), ExtractMode::Smart).unwrap();
        assert_eq!(d, out.join("project"));
        assert!(out.join("project/inner/f.txt").is_file());
        // Again: the name is taken, so "project (1)".
        let d = extract_job(&one, Some(&out), ExtractMode::Smart).unwrap();
        assert_eq!(d, out.join("project (1)"));

        // Several top items -> new folder named after the archive.
        let many = compress_job(&[src.join("project"), src.join("loose.txt")], ArchiveKind::TarZst).unwrap();
        let d = extract_job(&many, Some(&out), ExtractMode::Smart).unwrap();
        assert_eq!(d, out.join("src"));
        assert_eq!(names(&d), ["loose.txt", "project"]);

        // --folder: always a folder named after the archive.
        let d = extract_job(&one, Some(&out), ExtractMode::Folder).unwrap();
        assert_eq!(d, out.join("project (2)"));
        assert_eq!(names(&d), ["project"]);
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
        let d = extract_job(&path, None, ExtractMode::Smart).unwrap();
        assert_eq!(d, tmp.path().join("notes.txt"));
        assert_eq!(fs::read(&d).unwrap(), b"hello");
        assert_eq!(names(tmp.path()), ["notes.txt", "notes.txt.gz"]);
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
        let e = extract_job(&path, None, ExtractMode::Smart).unwrap_err();
        assert_eq!(e.code, ErrorCode::SafetyRefused, "{}", e.detail);
        assert_eq!(names(&dir), ["bad.tar"]);
        assert_eq!(names(tmp.path()), ["in"]);
    }
}
