//! Engine adapters: libvips, FFmpeg libs, libarchive, ... behind three entry points
//! ([`convert`], [`extract`], [`compress`]).
//!
//! Engines never open user files by path for reading: the caller (Rust) opens every file
//! and hands over handles, so long/Unicode paths and the sandbox work the same everywhere.
//! Engines also never pick output names or touch the source; the caller does that.
//!
//! This is also the worker's API: in phase 4 these run inside `spindle --worker`.

use spindle_core::{ArchiveKind, Detected, ErrorCode, Format};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;

pub mod archive;
pub mod audio;
mod ff;
pub mod gpu;
pub mod image;
pub mod markdown;
pub mod office;
pub mod quality;
mod readahead;
pub mod sheet;
pub mod text;
pub mod typeset;
pub mod versions;
pub mod video;

pub use archive::{ExtractOptions, Extracted};

/// Readable, seekable input (an open file in practice). Owned and `Send` because C engines
/// (libvips custom sources, FFmpeg AVIO) keep it for the length of the job.
pub trait Input: Read + Seek + Send + 'static {}
impl<T: Read + Seek + Send + 'static> Input for T {}

/// Writable, seekable, readable output: MP4 muxing seeks, libvips TIFF writing reads back.
/// The caller keeps its own handle to the same file (`File::try_clone`) to commit it afterwards.
pub trait Output: Read + Write + Seek + Send + 'static {}
impl<T: Read + Write + Seek + Send + 'static> Output for T {}

/// Engine options from the job (`options{}` in the protocol).
pub type Options = serde_json::Map<String, serde_json::Value>;

/// A failure with its user-facing code and a technical detail for logs.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("{code}: {detail}")]
pub struct EngineError {
    pub code: ErrorCode,
    pub detail: String,
    /// The GPU encoder (FFmpeg name) whose failure this is: the caller runs the job again on
    /// the CPU and the helper stops using that encoder (CLAUDE.md Failure handling).
    pub gpu_failed: Option<String>,
}

impl EngineError {
    pub fn new(code: ErrorCode, detail: impl Into<String>) -> Self {
        EngineError { code, detail: detail.into(), gpu_failed: None }
    }

    fn missing(engine: &str) -> Self {
        Self::new(ErrorCode::EngineMissing, format!("{engine} engine not built yet"))
    }
}

/// Map an I/O error to its user-facing code.
pub fn io_code(e: &io::Error) -> ErrorCode {
    match e.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => ErrorCode::OutOfSpace,
        _ => ErrorCode::IoError,
    }
}

/// Wraps an output and remembers the first write-side I/O error. C engines decode lazily,
/// so a failed save can mean "input is corrupt" or "disk is full"; this tells them apart.
pub struct TrackedOutput {
    inner: Box<dyn Output>,
    error: Arc<Mutex<Option<io::ErrorKind>>>,
}

/// Read back what [`TrackedOutput`] saw.
#[derive(Clone)]
pub struct WriteErrors(Arc<Mutex<Option<io::ErrorKind>>>);

impl WriteErrors {
    /// The code for a failed save: the write error if there was one, else `otherwise`.
    pub fn code_or(&self, otherwise: ErrorCode) -> ErrorCode {
        match *self.0.lock().unwrap_or_else(|p| p.into_inner()) {
            Some(kind) => io_code(&io::Error::from(kind)),
            None => otherwise,
        }
    }
}

impl TrackedOutput {
    pub fn new(inner: Box<dyn Output>) -> (Self, WriteErrors) {
        let error = Arc::new(Mutex::new(None));
        (TrackedOutput { inner, error: error.clone() }, WriteErrors(error))
    }

    fn track<T>(&self, r: io::Result<T>) -> io::Result<T> {
        if let Err(e) = &r {
            let mut slot = self.error.lock().unwrap_or_else(|p| p.into_inner());
            slot.get_or_insert(e.kind());
        }
        r
    }
}

impl Read for TrackedOutput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let r = self.inner.read(buf);
        self.track(r)
    }
}

impl Write for TrackedOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let r = self.inner.write(buf);
        self.track(r)
    }
    fn flush(&mut self) -> io::Result<()> {
        let r = self.inner.flush();
        self.track(r)
    }
}

impl Seek for TrackedOutput {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        let r = self.inner.seek(pos);
        self.track(r)
    }
}

/// Progress callback; percent is 0..=100.
pub trait Progress {
    fn percent(&mut self, p: f32);
}

impl<F: FnMut(f32)> Progress for F {
    fn percent(&mut self, p: f32) {
        self(p)
    }
}

/// What an engine did, for reports (`method` in the protocol).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub method: String,
    /// A GPU encoder that failed to start; the job was encoded on the CPU instead.
    pub gpu_failed: Option<String>,
}

/// True if this build has an engine that can produce `target` from `input` (a pair from the
/// target matrix). The matrix is the full plan; menus and `targets` offer only built pairs,
/// so nothing offered fails with `engine_missing` by design. Video pairs remux when the
/// container takes the codecs, else encode (OpenH264 / SVT-AV1).
/// Keep in step with `convert` below; `tests/conversions` checks the two agree.
pub fn built(input: Detected, target: Format) -> bool {
    use spindle_core::Category::*;
    match (input.format.category(), target.category()) {
        (Image, Image) => true,
        (Audio | Video, Audio) => true,
        // Remux, else encode.
        (Video, Video) => true,
        // Video -> GIF (palettegen/paletteuse).
        (Video, Image) => target == Format::Gif,
        // Animated GIF/WebP -> video (frames from libvips).
        (Image, Video) => input.animated,
        // Built-in documents (phase 6), and Office pairs when this build drives some Office
        // program (which one a machine uses: `office::built_for`, checked by the caller).
        (Document, Document) => {
            spindle_core::matrix::builtin_document(input.format, target)
                || (spindle_core::DocGroup::of(input.format).is_some() && cfg!(windows))
        }
        // image -> PDF (phase 9)
        _ => false,
    }
}

/// Convert one input to `target`, writing the whole result to `output`.
/// The caller has already checked the pair against the target matrix.
pub fn convert(
    input: Box<dyn Input>,
    detected: Detected,
    target: Format,
    options: &Options,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    use spindle_core::Category::*;
    if detected.format.category() == Image && target.category() == Image
        || target == Format::Pdf && detected.format.category() == Image
    {
        return image::convert(input, detected, target, options, output, progress);
    }
    if target.category() == Audio && matches!(detected.format.category(), Audio | Video) {
        return audio::convert(input, detected, target, options, output, progress);
    }
    if detected.format.category() == Image && detected.animated && target.category() == Video {
        return video::convert_animation(input, detected, target, options, output, progress);
    }
    if target.category() == Video || (target == Format::Gif && detected.format.category() == Video) {
        return video::convert(input, detected, target, options, output, progress);
    }
    if detected.format == Format::Csv && target == Format::Xlsx {
        return sheet::csv_to_xlsx(input, options, output, progress);
    }
    if detected.format == Format::Md && target == Format::Html {
        return markdown::to_html(input, options, output, progress);
    }
    if detected.format == Format::Md && target == Format::Pdf {
        return typeset::markdown_to_pdf(input, options, output, progress);
    }
    if detected.format == Format::Txt && target == Format::Pdf {
        return typeset::text_to_pdf(input, options, output, progress);
    }
    // Workbook -> CSV writes one file per sheet: `sheet::sheets_to_csv`, not this.
    let _ = (input, target, options, output, progress);
    Err(match detected.format.category() {
        Image => EngineError::new(ErrorCode::EngineMissing, "image -> video comes with the video engine"),
        Audio => EngineError::missing("audio (FFmpeg)"),
        Video => EngineError::missing("video (FFmpeg)"),
        Document => EngineError::missing("document"),
        Archive => EngineError::new(ErrorCode::UnsupportedFormat, "archives are extracted, not converted"),
    })
}

/// Extract an archive into `dest` (an empty folder the caller created and removes on failure).
pub fn extract(
    input: Box<dyn Input>,
    detected: Detected,
    dest: &Path,
    opts: &ExtractOptions,
    progress: &mut dyn Progress,
) -> Result<Extracted, EngineError> {
    archive::extract(input, detected, dest, opts, progress)
}

/// Pack `inputs` (files and folders) into one archive written to `output`, at the Fast
/// preset's levels.
pub fn compress(
    inputs: &[PathBuf],
    kind: ArchiveKind,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    archive::compress(inputs, kind, quality::Quality::Fast, output, progress)
}

/// [`compress`] at preset `q`'s levels (`quality.rs`).
pub fn compress_with(
    inputs: &[PathBuf],
    kind: ArchiveKind,
    q: quality::Quality,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    archive::compress(inputs, kind, q, output, progress)
}
