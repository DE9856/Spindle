//! Archives via libarchive: extraction with every safety rule from `CLAUDE.md`, and creation
//! of ZIP / 7Z / TAR.GZ / TAR.ZST.
//!
//! Extraction writes only inside `dest` (a fresh folder the caller made):
//! 1. ZIP/ISO headers are pre-checked (cheap: they have an index). Other formats are checked
//!    while streaming: declared entry size vs. remaining budget, and the 200x ratio on bytes
//!    actually written vs. compressed bytes read.
//! 2. Every write goes through `safety::Budget` (total bytes, entry count).
//! 3. Entry paths go through `paths::normalize_entry`; an escape attempt refuses the archive.
//! 4. Links go through `paths::ExtractGuard`; links pointing outside are skipped, writes
//!    through earlier links refuse the archive.
//! 6. Nothing is executed: only built-in decompressors are accepted (see `Reader::open`).

pub(crate) mod ffi;
mod handle;

use crate::{EngineError, Input, Output, Progress, TrackedOutput, io_code};
use handle::{Entry, Kind, NewEntry, Reader, Writer};
use spindle_core::paths::{EntryError, EntryPath, ExtractGuard, PathRules, normalize_entry};
use spindle_core::safety::{Budget, Caps, Declared, SafetyError, precheck};
use spindle_core::{ArchiveKind, Category, Detected, ErrorCode, Format, detect};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const CHUNK: usize = 256 * 1024;

/// Extraction settings.
#[derive(Debug, Clone, Copy)]
pub struct ExtractOptions<'a> {
    pub caps: Caps,
    pub rules: PathRules,
    /// File name for a bare compressed file (`notes.txt.gz` -> `notes.txt`).
    pub raw_name: &'a OsStr,
    pub password: Option<&'a str>,
    /// Bytes that may be written before the disk drops below the free-space margin
    /// (`spindle_core::space::write_limit`); `None` = unknown.
    pub disk_limit: Option<u64>,
    /// Set when the job is cancelled: stop between entries/chunks, delete only the file being
    /// written, and fail with `cancelled` (finished files stay in `dest`).
    pub cancel: Option<&'a std::sync::atomic::AtomicBool>,
}

/// Result of an extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub method: String,
    pub files: u64,
    pub bytes: u64,
    /// Entries not created: links pointing outside, devices/FIFOs, symlinks on Windows.
    pub skipped: u64,
    /// The archive was a single compressed file, not a container.
    pub raw: bool,
}

/// `safety_refused`, or `out_of_space` when the disk limit was hit.
fn cancelled(opts: &ExtractOptions) -> bool {
    opts.cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Relaxed))
}

/// Cancelled: `done` files kept, of `total` when the archive's index declared it (ZIP, ISO).
/// The detail is what History and the Queue show as "N of M".
fn cancel_error(done: u64, total: Option<u64>) -> EngineError {
    let detail = match total {
        Some(m) => format!("cancelled during extraction: kept {done} of {m} files"),
        None => format!("cancelled during extraction: kept {done} files"),
    };
    EngineError::new(ErrorCode::Cancelled, detail)
}

fn safety(e: SafetyError) -> EngineError {
    EngineError::new(e.code(), e.to_string())
}

fn unsafe_entry(name: &str, e: EntryError) -> EngineError {
    EngineError::new(ErrorCode::SafetyRefused, format!("entry `{name}`: {e}"))
}

fn io_err(what: &Path) -> impl Fn(std::io::Error) -> EngineError + '_ {
    move |e| EngineError::new(io_code(&e), format!("{}: {e}", what.display()))
}

/// Rule 1 from headers, for formats with a central index (skipping data is a seek). Also
/// returns how many files (not folders or links) the index lists.
fn prescan(
    input: Box<dyn Input>,
    format: Format,
    caps: &Caps,
    budget: &Budget,
) -> Result<(Box<dyn Input>, u64), EngineError> {
    let mut r = Reader::open(input, format, None)?;
    let mut d = Declared::default();
    let mut files = 0;
    while let Some(e) = r.next_entry()? {
        d.entries += 1;
        if matches!(e.kind, Kind::File | Kind::Hardlink) {
            files += 1;
        }
        d.total_uncompressed = d.total_uncompressed.saturating_add(e.size.unwrap_or(0));
        if d.entries > caps.max_entries {
            break; // enough to refuse
        }
    }
    let mut input = r.into_input();
    d.archive_bytes =
        input.seek(SeekFrom::End(0)).map_err(|e| EngineError::new(io_code(&e), e.to_string()))?;
    input.seek(SeekFrom::Start(0)).map_err(|e| EngineError::new(io_code(&e), e.to_string()))?;
    precheck(&d, caps).map_err(safety)?;
    budget.check_declared(d.total_uncompressed).map_err(safety)?;
    Ok((input, files))
}

fn set_mtime(file: &File, mtime: i64) {
    if mtime > 0 {
        let _ = file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(mtime as u64));
    }
}

/// Keep the executable bit (never setuid/setgid/sticky).
#[cfg(unix)]
fn set_exec(path: &Path, perm: u32) {
    use std::os::unix::fs::PermissionsExt;
    if perm & 0o111 != 0 {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
    }
}
#[cfg(not(unix))]
fn set_exec(_: &Path, _: u32) {}

#[cfg(unix)]
fn make_symlink(target: &str, at: &Path) -> std::io::Result<bool> {
    std::os::unix::fs::symlink(target, at).map(|()| true)
}
/// Creating symlinks on Windows needs a privilege; skip them (counted as skipped).
#[cfg(not(unix))]
fn make_symlink(_: &str, _: &Path) -> std::io::Result<bool> {
    Ok(false)
}

/// Make room for a file at `p`: a duplicate entry replaces an earlier regular file
/// (later wins, as in tar). Anything else in the way is an error.
fn clear_slot(p: &Path) -> Result<(), EngineError> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_file() => fs::remove_file(p).map_err(io_err(p)),
        Ok(_) => Err(EngineError::new(
            ErrorCode::SafetyRefused,
            format!("{} already exists and is not a file", p.display()),
        )),
        Err(_) => Ok(()),
    }
}

fn mkparent(p: &Path) -> Result<(), EngineError> {
    match p.parent() {
        Some(parent) => fs::create_dir_all(parent).map_err(io_err(parent)),
        None => Ok(()),
    }
}

struct Extraction<'a> {
    r: Reader,
    dest: &'a Path,
    opts: &'a ExtractOptions<'a>,
    budget: Budget,
    guard: ExtractGuard,
    buf: Vec<u8>,
    out: Extracted,
    /// Files the archive's index lists, when it has one (for "N of M" on cancel).
    total_files: Option<u64>,
    archive_bytes: u64,
    last_percent: f32,
}

impl Extraction<'_> {
    fn progress(&mut self, progress: &mut dyn Progress) {
        let p = (self.r.consumed() as f32 / self.archive_bytes.max(1) as f32 * 100.0).min(99.0);
        if p - self.last_percent >= 1.0 {
            self.last_percent = p;
            progress.percent(p);
        }
    }

    fn write_file(&mut self, e: &Entry, at: &Path, progress: &mut dyn Progress) -> Result<(), EngineError> {
        if let Some(size) = e.size {
            let after = self.budget.written().saturating_add(size);
            self.budget.check_declared(after).map_err(safety)?;
            if size > self.budget.remaining() {
                return Err(safety(SafetyError::TooLarge {
                    declared: size,
                    cap: self.opts.caps.max_total_bytes,
                }));
            }
        }
        mkparent(at)?;
        clear_slot(at)?;
        // create_new: never follows or replaces whatever might be there.
        let mut f = OpenOptions::new().write(true).create_new(true).open(at).map_err(io_err(at))?;
        loop {
            if cancelled(self.opts) {
                drop(f);
                let _ = fs::remove_file(at); // the one partial file; finished ones stay
                return Err(cancel_error(self.out.files, self.total_files));
            }
            let n = self.r.read_data(&mut self.buf)?;
            if n == 0 {
                break;
            }
            self.budget.add_bytes(n as u64).map_err(safety)?;
            self.budget.check_ratio(self.r.consumed()).map_err(safety)?;
            f.write_all(&self.buf[..n]).map_err(io_err(at))?;
            self.progress(progress);
        }
        set_mtime(&f, e.mtime);
        drop(f);
        set_exec(at, e.perm);
        self.out.files += 1;
        Ok(())
    }

    /// Copy an already-extracted file (hardlink fallback), counting the bytes.
    fn copy_within(&mut self, from: &Path, to: &Path) -> Result<(), EngineError> {
        let len = fs::metadata(from).map_err(io_err(from))?.len();
        self.budget.add_bytes(len).map_err(safety)?;
        fs::copy(from, to).map_err(io_err(to))?;
        Ok(())
    }

    fn entry(&mut self, e: Entry, progress: &mut dyn Progress) -> Result<(), EngineError> {
        self.budget.add_entry().map_err(safety)?;
        if self.r.is_raw() {
            // A single compressed file: its "entry" is the whole stream.
            self.out.raw = true;
            let at = self.dest.join(self.opts.raw_name);
            return self.write_file(&Entry { size: None, ..e }, &at, progress);
        }
        let Some(path) =
            normalize_entry(&e.path, self.opts.rules).map_err(|err| unsafe_entry(&e.path, err))?
        else {
            return Ok(()); // "./": the root itself
        };
        let at = path.under(self.dest);
        match e.kind {
            Kind::Dir => {
                self.guard.check_entry(&path).map_err(|err| unsafe_entry(&e.path, err))?;
                fs::create_dir_all(&at).map_err(io_err(&at))
            }
            Kind::File => {
                self.guard.check_entry(&path).map_err(|err| unsafe_entry(&e.path, err))?;
                self.write_file(&e, &at, progress)
            }
            Kind::Symlink => {
                let target = e.link.as_deref().unwrap_or("");
                match self.guard.check_symlink(&path, target) {
                    // Rule 4: a link pointing outside is skipped, not followed.
                    Err(EntryError::LinkEscapes | EntryError::EmptyLink) => {
                        self.out.skipped += 1;
                        Ok(())
                    }
                    Err(err) => Err(unsafe_entry(&e.path, err)),
                    Ok(()) => {
                        mkparent(&at)?;
                        clear_slot(&at)?;
                        if !make_symlink(target, &at).map_err(io_err(&at))? {
                            self.out.skipped += 1;
                        }
                        Ok(())
                    }
                }
            }
            Kind::Hardlink => {
                let target: EntryPath = self
                    .guard
                    .check_hardlink(&path, e.link.as_deref().unwrap_or(""))
                    .map_err(|err| unsafe_entry(&e.path, err))?;
                let from = target.under(self.dest);
                if !fs::symlink_metadata(&from).is_ok_and(|m| m.is_file()) {
                    self.out.skipped += 1; // target missing or not a regular file
                    return Ok(());
                }
                mkparent(&at)?;
                clear_slot(&at)?;
                if fs::hard_link(&from, &at).is_err() {
                    self.copy_within(&from, &at)?;
                }
                self.out.files += 1;
                Ok(())
            }
            Kind::Other => {
                self.out.skipped += 1; // devices, FIFOs, sockets: never created
                Ok(())
            }
        }
    }
}

/// Extract `input` (detected as an archive) into `dest`, an empty folder the caller created
/// and deletes on failure.
pub fn extract(
    input: Box<dyn Input>,
    detected: Detected,
    dest: &Path,
    opts: &ExtractOptions,
    progress: &mut dyn Progress,
) -> Result<Extracted, EngineError> {
    let format = detected.format;
    let budget = Budget::new(opts.caps).with_disk_limit(opts.disk_limit);
    let (mut input, total_files) = match format {
        Format::Zip | Format::Iso => {
            let (input, files) = prescan(input, format, &opts.caps, &budget)?;
            (input, Some(files))
        }
        _ => (input, None),
    };
    let archive_bytes = input.seek(SeekFrom::End(0)).and_then(|n| input.seek(SeekFrom::Start(0)).map(|_| n));
    let archive_bytes = archive_bytes.map_err(|e| EngineError::new(io_code(&e), e.to_string()))?;
    let r = Reader::open(input, format, opts.password)?;
    let mut x = Extraction {
        r,
        dest,
        opts,
        budget,
        guard: ExtractGuard::new(opts.rules),
        buf: vec![0; CHUNK],
        out: Extracted { method: "libarchive".into(), files: 0, bytes: 0, skipped: 0, raw: false },
        total_files,
        archive_bytes,
        last_percent: 0.0,
    };
    while let Some(e) = x.r.next_entry()? {
        if cancelled(opts) {
            return Err(cancel_error(x.out.files, x.total_files));
        }
        if e.encrypted {
            if format != Format::Zip {
                return Err(EngineError::new(
                    ErrorCode::UnsupportedFormat,
                    "encrypted 7z/rar archives are not supported",
                ));
            }
            if opts.password.is_none() {
                return Err(EngineError::new(
                    ErrorCode::PasswordRequired,
                    format!("`{}` is encrypted", e.path),
                ));
            }
        }
        x.entry(e, progress)?;
    }
    progress.percent(100.0);
    x.out.bytes = x.budget.written();
    Ok(x.out)
}

// ------------------------------------------------------------------------------------------
// Creation
// ------------------------------------------------------------------------------------------

/// Formats that won't shrink: stored, not deflated, in ZIPs.
fn already_compressed(f: Format) -> bool {
    use Format::*;
    match f.category() {
        Category::Video | Category::Archive => true,
        Category::Audio => !matches!(f, Wav | Aiff),
        Category::Image => !matches!(f, Bmp | Tiff | Svg | Ico),
        Category::Document => matches!(f, Pdf | Docx | Xlsx | Pptx | Odt | Ods | Odp),
    }
}

/// Bits per byte above which a sample is treated as incompressible (already compressed or
/// encrypted data scores ~7.99; text ~4-5; executables ~6).
const INCOMPRESSIBLE_BITS: f64 = 7.8;

/// Order-0 Shannon entropy of `sample`, in bits per byte. Microseconds for 64 KB.
fn entropy(sample: &[u8]) -> f64 {
    if sample.is_empty() {
        return 0.0;
    }
    let mut counts = [0u32; 256];
    for &b in sample {
        counts[b as usize] += 1;
    }
    let n = sample.len() as f64;
    counts
        .iter()
        .filter(|c| **c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// Won't shrink: a known compressed format, or a random-looking sample. Small samples
/// (< 4 KB) can't show high entropy reliably, so only the format decides for them.
fn incompressible(head: &[u8], name: Option<&OsStr>) -> bool {
    detect(head, name).is_some_and(|d| already_compressed(d.format))
        || (head.len() >= 4096 && entropy(head) >= INCOMPRESSIBLE_BITS)
}

/// 7z compresses everything as one stream, so choose for the whole archive from the share
/// of incompressible bytes: LZMA2 crawls on random data (153 MB took 47 s at level 3).
fn seven_zip_options(items: &[Item], level: u32) -> Result<String, EngineError> {
    let (mut total, mut stuck) = (0u64, 0u64);
    let mut head = vec![0u8; 64 * 1024];
    for item in items {
        let meta = fs::symlink_metadata(&item.disk).map_err(io_err(&item.disk))?;
        if !meta.is_file() {
            continue;
        }
        let mut f = File::open(&item.disk).map_err(io_err(&item.disk))?;
        let got = read_up_to(&mut f, &mut head).map_err(io_err(&item.disk))?;
        total += meta.len();
        if incompressible(&head[..got], item.disk.file_name()) {
            stuck += meta.len();
        }
    }
    let share = if total == 0 { 0.0 } else { stuck as f64 / total as f64 };
    // LZMA2 is slow on random data at any level (mixed 191 MB: level 3 24 s, level 1 11 s,
    // level 0 10 s) and libarchive can't store single files inside a 7z: pick per archive.
    // Mostly compressible: the preset's level (`quality.rs`); a mixed archive stays at 1
    // whatever the preset (higher levels mostly spend time on the random part).
    Ok(if share >= 0.9 {
        "7zip:compression=copy".to_owned()
    } else if share >= 0.1 {
        "7zip:compression=lzma2,7zip:compression-level=1".to_owned()
    } else {
        format!("7zip:compression=lzma2,7zip:compression-level={level}")
    })
}

fn read_up_to(f: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match f.read(&mut buf[got..])? {
            0 => break,
            n => got += n,
        }
    }
    Ok(got)
}

/// An item to pack: where it is on disk and its name inside the archive.
struct Item {
    disk: PathBuf,
    name: Vec<u8>,
    utf8: bool,
}

fn name_bytes(parts: &[&OsStr]) -> (Vec<u8>, bool) {
    let joined: Vec<&str> = parts.iter().filter_map(|p| p.to_str()).collect();
    if joined.len() == parts.len() {
        return (joined.join("/").into_bytes(), true);
    }
    // Non-UTF-8 names (Linux): keep the raw bytes, never lossy.
    let mut out = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(p.as_encoded_bytes());
    }
    (out, false)
}

/// Walk inputs (not following symlinks), sorted for reproducible archives.
fn collect(inputs: &[PathBuf]) -> Result<Vec<Item>, EngineError> {
    fn walk(
        disk: &Path,
        prefix: &mut Vec<std::ffi::OsString>,
        out: &mut Vec<Item>,
    ) -> Result<(), EngineError> {
        let meta = fs::symlink_metadata(disk).map_err(io_err(disk))?;
        let parts: Vec<&OsStr> = prefix.iter().map(|p| p.as_os_str()).collect();
        let (name, utf8) = name_bytes(&parts);
        out.push(Item { disk: disk.to_path_buf(), name, utf8 });
        if meta.is_dir() {
            let mut children: Vec<_> = fs::read_dir(disk)
                .map_err(io_err(disk))?
                .map(|e| e.map(|e| e.file_name()))
                .collect::<Result<_, _>>()
                .map_err(io_err(disk))?;
            children.sort();
            for c in children {
                prefix.push(c.clone());
                walk(&disk.join(&c), prefix, out)?;
                prefix.pop();
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for input in inputs {
        let name = input.file_name().ok_or_else(|| {
            EngineError::new(ErrorCode::PathError, format!("{}: no file name", input.display()))
        })?;
        walk(input, &mut vec![name.to_owned()], &mut out)?;
    }
    Ok(out)
}

fn unix_perm(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        if meta.is_dir() { 0o755 } else { 0o644 }
    }
}

fn mtime_secs(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Pack `inputs` (files and folders, recursively) into a new archive on `output`.
/// Names inside start at each input's own name (`Photos/a.jpg`).
pub fn compress(
    inputs: &[PathBuf],
    kind: ArchiveKind,
    q: crate::quality::Quality,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<crate::Outcome, EngineError> {
    let (_, lzma, zstd) = crate::quality::archive_levels(q);
    let deflate = crate::quality::deflate_level(q, zlib_ng());
    let (format, filter, options) = match kind {
        ArchiveKind::Zip => ("zip", None, format!("zip:compression-level={deflate},zip:hdrcharset=UTF-8")),
        ArchiveKind::SevenZ => ("7zip", None, String::new()),
        ArchiveKind::TarGz => ("pax", Some("gzip"), format!("gzip:compression-level={deflate}")),
        // High levels are single-threaded and slow (19: 80 MB in 180 s): use every core there
        // (no gain at level 3, `perf.md`).
        ArchiveKind::TarZst => ("pax", Some("zstd"), zstd_options(zstd)),
    };
    let method = format!("libarchive:{}", kind.ext());
    pack(inputs, format, filter, &options, lzma, kind == ArchiveKind::Zip, output, progress, method)
}

/// Whether libarchive was built against zlib-ng (Fedora's `zlib-ng-compat`): its version
/// string names the zlib it uses, e.g. `zlib/1.3.1.zlib-ng`.
fn zlib_ng() -> bool {
    static NG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *NG.get_or_init(|| {
        // SAFETY: a plain getter returning a static NUL-terminated string (or null).
        let p = unsafe { ffi::archive_version_details() };
        !p.is_null() && unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().contains("zlib-ng")
    })
}

fn zstd_options(level: u32) -> String {
    if level >= 10 {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        format!("zstd:compression-level={level},zstd:threads={threads}")
    } else {
        format!("zstd:compression-level={level}")
    }
}

/// Fixture generator only: formats Spindle reads but never creates (tar, tar.bz2, tar.xz, iso).
#[cfg(feature = "fixtures")]
pub fn pack_for_fixtures(
    inputs: &[PathBuf],
    format: &str,
    filter: Option<&str>,
    output: Box<dyn Output>,
) -> Result<crate::Outcome, EngineError> {
    pack(inputs, format, filter, "", 3, false, output, &mut |_| {}, format!("fixture:{format}"))
}

#[allow(clippy::too_many_arguments)]
fn pack(
    inputs: &[PathBuf],
    format: &str,
    filter: Option<&str>,
    options: &str,
    lzma_level: u32,
    zip_store_check: bool,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
    method: String,
) -> Result<crate::Outcome, EngineError> {
    let items = collect(inputs)?;
    let options = if format == "7zip" { seven_zip_options(&items, lzma_level)? } else { options.to_owned() };
    let (output, write_errors) = TrackedOutput::new(output);
    let mut w = Writer::new(format, filter, &options, Box::new(output))?;
    let total: u64 = items.len() as u64;
    let mut head = vec![0u8; 64 * 1024];
    let mut buf = vec![0u8; CHUNK];
    for (i, item) in items.iter().enumerate() {
        let meta = fs::symlink_metadata(&item.disk).map_err(io_err(&item.disk))?;
        let base = |kind, size, link| NewEntry {
            path: &item.name,
            utf8: item.utf8,
            kind,
            size,
            perm: unix_perm(&meta),
            mtime: mtime_secs(&meta),
            link,
        };
        if meta.is_dir() {
            w.header(&base(Kind::Dir, 0, None))?;
        } else if meta.file_type().is_symlink() {
            let target = fs::read_link(&item.disk).map_err(io_err(&item.disk))?;
            let target = target.as_os_str().as_encoded_bytes().to_vec();
            w.header(&base(Kind::Symlink, 0, Some(&target)))?;
        } else if meta.is_file() {
            let mut f = File::open(&item.disk).map_err(io_err(&item.disk))?;
            let size = meta.len();
            let mut got = 0;
            while got < head.len() {
                match f.read(&mut head[got..]).map_err(io_err(&item.disk))? {
                    0 => break,
                    n => got += n,
                }
            }
            if zip_store_check {
                w.zip_store(incompressible(&head[..got], item.disk.file_name()));
            }
            w.header(&base(Kind::File, size, None))?;
            // Exactly `size` bytes, even if the file changes while we read it.
            let mut left = size;
            let first = (got as u64).min(left) as usize;
            w.data(&head[..first])?;
            left -= first as u64;
            while left > 0 {
                let want = (left as usize).min(buf.len());
                let n = f.read(&mut buf[..want]).map_err(io_err(&item.disk))?;
                if n == 0 {
                    return Err(EngineError::new(
                        ErrorCode::IoError,
                        format!("{} shrank while reading", item.disk.display()),
                    ));
                }
                w.data(&buf[..n])?;
                left -= n as u64;
            }
        } else {
            continue; // devices, sockets, FIFOs
        }
        w.finish_entry()?;
        progress.percent((i + 1) as f32 / total.max(1) as f32 * 99.0);
    }
    w.close().map_err(|e| EngineError::new(write_errors.code_or(e.code), e.detail))?;
    progress.percent(100.0);
    Ok(crate::Outcome { method, gpu_failed: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entropy_tells_random_from_text() {
        let text = "the quick brown fox jumps over the lazy dog ".repeat(2000);
        assert!(entropy(text.as_bytes()) < 5.0);
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let random: Vec<u8> = (0..65536)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        assert!(entropy(&random) > 7.99);
        assert!(incompressible(&random, None));
        assert!(!incompressible(text.as_bytes(), None));
        assert!(!incompressible(&random[..1000], None), "tiny samples: format decides");
        assert!(incompressible(b"\x89PNG\r\n\x1a\nrest", None), "known compressed format");
        assert_eq!(entropy(&[]), 0.0);
    }
}
