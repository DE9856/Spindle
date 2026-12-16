//! Spindle core: job model, protocol, format detection, target matrix, path rules and
//! archive safety checks. Pure Rust, no OS-specific code, no I/O.

pub mod error;
pub mod format;
pub mod gpu;
pub mod matrix;
pub mod notice;
pub mod office;
pub mod paths;
pub mod protocol;
pub mod safety;
pub mod sandbox;
pub mod settings;
pub mod space;
pub mod versions;

pub use error::ErrorCode;
pub use format::{Category, Detected, Format, detect};
pub use matrix::{ArchiveKind, Capabilities, convert_targets};
pub use office::{DocGroup, OfficeApp, OfficeInstall};
pub use paths::PathRules;
