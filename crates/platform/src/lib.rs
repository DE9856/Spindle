//! OS integration behind one trait (menus, IPC, sandbox, notify). Phase 2.
//! All OS-specific code lives in this crate; `core` takes these values as parameters.

use khepri_core::{Capabilities, PathRules};

/// Naming rules of the filesystem on this OS.
pub const PATH_RULES: PathRules = if cfg!(windows) { PathRules::WINDOWS } else { PathRules::UNIX };

/// Optional engines present on this machine. Office/LibreOffice detection comes in phase 6.
pub fn capabilities() -> Capabilities {
    Capabilities { office: false }
}
