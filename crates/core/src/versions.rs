//! A linked library as the About screen lists it (filled by `engines::versions`).

/// One linked library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Library {
    pub name: &'static str,
    /// Run-time version, or what it's part of ("in FFmpeg").
    pub version: String,
    pub licence: &'static str,
    /// Where its source is (LGPL: the user's right to get and replace it).
    pub source: &'static str,
}
