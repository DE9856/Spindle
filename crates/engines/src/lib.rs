//! Engine adapters: libvips, FFmpeg libs, libarchive, ... behind three entry points
//! ([`convert`], [`extract`], [`compress`]).
//!
//! Engines never open user files by path for reading: the caller (Rust) opens every file
//! and hands over handles, so long/Unicode paths and the sandbox work the same everywhere.
//! Engines also never pick output names or touch the source; the caller does that.
//!
//! This is also the worker's API: in phase 4 these run inside `khepri --worker`.

use khepri_core::{ArchiveKind, Detected, ErrorCode, Format, safety::Caps};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Readable, seekable input (an open file in practice).
pub trait Input: Read + Seek {}
impl<T: Read + Seek> Input for T {}

/// Writable, seekable output (MP4 muxing and libvips targets need to seek).
pub trait Output: Write + Seek {}
impl<T: Write + Seek> Output for T {}

/// Engine options from the job (`options{}` in the protocol).
pub type Options = serde_json::Map<String, serde_json::Value>;

/// A failure with its user-facing code and a technical detail for logs.
#[derive(Debug, Error, PartialEq, Eq)]
#[error("{code}: {detail}")]
pub struct EngineError {
    pub code: ErrorCode,
    pub detail: String,
}

impl EngineError {
    pub fn new(code: ErrorCode, detail: impl Into<String>) -> Self {
        EngineError { code, detail: detail.into() }
    }

    fn missing(engine: &str) -> Self {
        Self::new(ErrorCode::EngineMissing, format!("{engine} engine not built yet"))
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
}

/// Convert one input to `target`, writing the whole result to `output`.
/// The caller has already checked the pair against the target matrix.
pub fn convert(
    input: &mut dyn Input,
    detected: Detected,
    target: Format,
    options: &Options,
    output: &mut dyn Output,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    let _ = (input, target, options, output, progress);
    use khepri_core::Category::*;
    Err(match detected.format.category() {
        Image => EngineError::missing("image (libvips)"),
        Audio => EngineError::missing("audio (FFmpeg)"),
        Video => EngineError::missing("video (FFmpeg)"),
        Document => EngineError::missing("document"),
        Archive => EngineError::new(ErrorCode::UnsupportedFormat, "archives are extracted, not converted"),
    })
}

/// Result of an extraction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub method: String,
    pub files: u64,
    pub bytes: u64,
}

/// Extract an archive into `dest` (an empty folder the caller created).
/// Must enforce `caps` with `khepri_core::safety` and `khepri_core::paths::ExtractGuard`.
pub fn extract(
    input: &mut dyn Input,
    detected: Detected,
    dest: &Path,
    caps: &Caps,
    progress: &mut dyn Progress,
) -> Result<Extracted, EngineError> {
    let _ = (input, detected, dest, caps, progress);
    Err(EngineError::missing("archive (libarchive)"))
}

/// Pack `inputs` (files and folders) into one archive written to `output`.
pub fn compress(
    inputs: &[PathBuf],
    kind: ArchiveKind,
    output: &mut dyn Output,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    let _ = (inputs, kind, output, progress);
    Err(EngineError::missing("archive (libarchive)"))
}
