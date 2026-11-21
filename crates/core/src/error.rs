//! User-facing error codes. Each maps to exactly one fixed sentence.

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    UnsupportedFormat,
    CorruptFile,
    NoStream,
    EngineMissing,
    SafetyRefused,
    PasswordRequired,
    OutOfSpace,
    Timeout,
    WorkerCrash,
    Cancelled,
    IoError,
    PathError,
}

impl ErrorCode {
    pub const ALL: &'static [ErrorCode] = &[
        Self::UnsupportedFormat,
        Self::CorruptFile,
        Self::NoStream,
        Self::EngineMissing,
        Self::SafetyRefused,
        Self::PasswordRequired,
        Self::OutOfSpace,
        Self::Timeout,
        Self::WorkerCrash,
        Self::Cancelled,
        Self::IoError,
        Self::PathError,
    ];

    /// The one sentence shown to the user for this code.
    pub fn sentence(self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "This file type can't be converted to that format.",
            Self::CorruptFile => "The file is damaged or incomplete.",
            Self::NoStream => "The file has no audio or video to convert.",
            Self::EngineMissing => "The engine needed for this conversion isn't installed.",
            Self::SafetyRefused => "The file was not processed because it looks unsafe or is too large.",
            Self::PasswordRequired => "The file is password-protected.",
            Self::OutOfSpace => "There isn't enough free disk space.",
            Self::Timeout => "The job took too long and was stopped.",
            Self::WorkerCrash => "The converter stopped unexpectedly while working on this file.",
            Self::Cancelled => "The job was cancelled.",
            Self::IoError => "The file couldn't be read or written.",
            Self::PathError => "The file name or location can't be used.",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "unsupported_format",
            Self::CorruptFile => "corrupt_file",
            Self::NoStream => "no_stream",
            Self::EngineMissing => "engine_missing",
            Self::SafetyRefused => "safety_refused",
            Self::PasswordRequired => "password_required",
            Self::OutOfSpace => "out_of_space",
            Self::Timeout => "timeout",
            Self::WorkerCrash => "worker_crash",
            Self::Cancelled => "cancelled",
            Self::IoError => "io_error",
            Self::PathError => "path_error",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&crate::safety::SafetyError> for ErrorCode {
    fn from(_: &crate::safety::SafetyError) -> Self {
        ErrorCode::SafetyRefused
    }
}

impl From<&crate::paths::PathError> for ErrorCode {
    fn from(_: &crate::paths::PathError) -> Self {
        ErrorCode::PathError
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serde_name_matches_as_str() {
        for c in ErrorCode::ALL {
            assert_eq!(serde_json::to_string(c).unwrap(), format!("\"{}\"", c.as_str()));
            assert!(c.sentence().ends_with('.'));
        }
    }
}
