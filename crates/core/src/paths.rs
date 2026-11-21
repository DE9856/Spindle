//! Path rules: output naming, safe renames, archive entry normalization.
//!
//! No OS-specific code: the caller passes [`PathRules`] for the OS it runs on
//! (`platform` decides). User paths stay `OsStr`/`Path` and are never converted lossily.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Naming rules of the filesystem being written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathRules {
    /// Windows rules: reserved device names, no trailing dot/space, `<>:"|?*` forbidden,
    /// case-insensitive names.
    pub windows: bool,
}

impl PathRules {
    pub const WINDOWS: PathRules = PathRules { windows: true };
    pub const UNIX: PathRules = PathRules { windows: false };
}

/// Highest `(n)` suffix tried before giving up on a free output name.
pub const MAX_COLLISION_SUFFIX: u32 = 9999;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PathError {
    #[error("source path has no file name")]
    NoFileName,
    #[error("no free output name after {MAX_COLLISION_SUFFIX} tries")]
    NoFreeName,
}

/// True for Windows device names (`CON`, `nul.txt`, `COM1.tar.gz`, `LPT¹`...), any case.
/// Windows ignores everything from the first dot, and trailing spaces before it.
pub fn is_windows_reserved(component: &str) -> bool {
    let base = component.split('.').next().unwrap_or("").trim_end_matches(' ');
    let upper = base.to_ascii_uppercase();
    match upper.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        _ => {
            let (prefix, digit) = (upper.get(..3), upper.get(3..));
            matches!(prefix, Some("COM" | "LPT"))
                && matches!(
                    digit,
                    Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
                )
        }
    }
}

/// Make one file/folder name safe to create: `CON.mp4` -> `CON_.mp4`, `name.` -> `name._`.
/// Names that are already safe come back unchanged. Unix rules change nothing.
pub fn safe_component(name: &OsStr, rules: PathRules) -> OsString {
    if !rules.windows {
        return name.to_owned();
    }
    let Some(s) = name.to_str() else {
        // Not valid Unicode (lone surrogate): reserved names are ASCII, but a non-UTF-8
        // tail could still follow one. Prefixing is always safe and needs no slicing.
        let starts_reserved = name
            .as_encoded_bytes()
            .split(|&b| b == b'.')
            .next()
            .and_then(|b| std::str::from_utf8(b).ok())
            .is_some_and(is_windows_reserved);
        let mut out = OsString::new();
        if starts_reserved {
            out.push("_");
        }
        out.push(name);
        if out.as_encoded_bytes().last().is_some_and(|b| *b == b'.' || *b == b' ') {
            out.push("_");
        }
        return out;
    };
    let mut out = String::with_capacity(s.len() + 2);
    if is_windows_reserved(s) {
        let cut = s.find('.').unwrap_or(s.len());
        out.push_str(&s[..cut]);
        out.push('_');
        out.push_str(&s[cut..]);
    } else {
        out.push_str(s);
    }
    if out.ends_with('.') || out.ends_with(' ') {
        out.push('_');
    }
    OsString::from(out)
}

/// The name stem used for outputs: `photo.jpg` -> `photo`, `backup.tar.gz` -> `backup`.
pub fn output_stem(source: &Path) -> Option<&OsStr> {
    let stem = Path::new(source.file_name()?).file_stem()?;
    let ext = source.extension().and_then(OsStr::to_str).map(str::to_ascii_lowercase);
    if matches!(ext.as_deref(), Some("gz" | "bz2" | "xz" | "zst" | "lz" | "lzma" | "z"))
        && Path::new(stem).extension().is_some_and(|e| e.eq_ignore_ascii_case("tar"))
    {
        return Path::new(stem).file_stem();
    }
    Some(stem)
}

/// `name (n).ext`, or `name (n)` when `ext` is empty.
fn numbered(stem: &OsStr, n: u32, ext: &str) -> OsString {
    let mut s = stem.to_owned();
    if n > 0 {
        s.push(format!(" ({n})"));
    }
    if !ext.is_empty() {
        s.push(".");
        s.push(ext);
    }
    s
}

/// Pick a free path in `dir` for `stem` + `ext` (`ext` without dot, may be empty for folders).
/// Tries `name.ext`, then `name (1).ext`, `name (2).ext`... `taken` reports whether a candidate
/// is already used (on disk, or reserved by another job in the batch). On Windows the
/// filesystem is case-insensitive, so `taken` should compare accordingly; see [`name_key`].
pub fn free_path(
    dir: &Path,
    stem: &OsStr,
    ext: &str,
    rules: PathRules,
    mut taken: impl FnMut(&Path) -> bool,
) -> Result<PathBuf, PathError> {
    for n in 0..=MAX_COLLISION_SUFFIX {
        let candidate = dir.join(safe_component(&numbered(stem, n, ext), rules));
        if !taken(&candidate) {
            return Ok(candidate);
        }
    }
    Err(PathError::NoFreeName)
}

/// Output path for converting `source` to a file with extension `ext`, next to the source.
pub fn output_path(
    source: &Path,
    ext: &str,
    rules: PathRules,
    taken: impl FnMut(&Path) -> bool,
) -> Result<PathBuf, PathError> {
    let stem = output_stem(source).ok_or(PathError::NoFileName)?;
    let dir = source.parent().unwrap_or(Path::new(""));
    free_path(dir, stem, ext, rules, taken)
}

/// The temporary name an output is written under before the final rename.
pub fn part_path(output: &Path) -> PathBuf {
    let mut s = output.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

/// Key for comparing names on this filesystem: lowercased on Windows.
pub fn name_key(name: &OsStr, rules: PathRules) -> OsString {
    match (rules.windows, name.to_str()) {
        (true, Some(s)) => OsString::from(s.to_lowercase()),
        _ => name.to_owned(),
    }
}

// ---------------------------------------------------------------------------------------
// Archive entries
// ---------------------------------------------------------------------------------------

/// Why an archive entry name or link is refused.
#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum EntryError {
    #[error("absolute path")]
    Absolute,
    #[error("drive letter or UNC path")]
    Drive,
    #[error("`..` component")]
    ParentDir,
    #[error("NUL byte in name")]
    Nul,
    #[error("reserved Windows name `{0}`")]
    Reserved(String),
    #[error("character not allowed on Windows in `{0}`")]
    InvalidChar(String),
    #[error("name ends with dot or space: `{0}`")]
    TrailingDotOrSpace(String),
    #[error("path goes through a link extracted earlier")]
    ThroughLink,
    #[error("link points outside the target folder")]
    LinkEscapes,
    #[error("empty link target")]
    EmptyLink,
}

/// A normalized, relative archive entry path: non-empty components, no `.`/`..`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntryPath(Vec<String>);

impl EntryPath {
    pub fn components(&self) -> &[String] {
        &self.0
    }

    /// Where this entry goes under `target`.
    pub fn under(&self, target: &Path) -> PathBuf {
        let mut p = target.to_path_buf();
        p.extend(&self.0);
        p
    }

    /// `a/b/c`, for reports.
    pub fn display(&self) -> String {
        self.0.join("/")
    }

    fn key(components: &[String], rules: PathRules) -> String {
        let s = components.join("/");
        if rules.windows { s.to_lowercase() } else { s }
    }
}

fn check_component(c: &str, rules: PathRules) -> Result<(), EntryError> {
    if !rules.windows {
        return Ok(());
    }
    if c.chars().any(|ch| matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (ch as u32) < 0x20) {
        return Err(EntryError::InvalidChar(c.to_owned()));
    }
    if c.ends_with('.') || c.ends_with(' ') {
        return Err(EntryError::TrailingDotOrSpace(c.to_owned()));
    }
    if is_windows_reserved(c) {
        return Err(EntryError::Reserved(c.to_owned()));
    }
    Ok(())
}

fn split_entry(name: &str) -> Result<Vec<&str>, EntryError> {
    if name.contains('\0') {
        return Err(EntryError::Nul);
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(EntryError::Drive);
    }
    if name.starts_with("//") || name.starts_with("\\\\") {
        return Err(EntryError::Drive);
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(EntryError::Absolute);
    }
    // Backslash is a separator in ZIPs made on Windows, and on Windows itself.
    Ok(name.split(['/', '\\']).filter(|c| !c.is_empty() && *c != ".").collect())
}

/// Normalize an archive entry name (as UTF-8 from libarchive) into a relative path.
/// `Ok(None)` means the entry names the target root itself (`./`) and is skipped.
/// Any `..` is refused, even if it would stay inside: it has no legitimate use.
pub fn normalize_entry(name: &str, rules: PathRules) -> Result<Option<EntryPath>, EntryError> {
    let parts = split_entry(name)?;
    let mut out = Vec::with_capacity(parts.len());
    for c in parts {
        if c == ".." {
            return Err(EntryError::ParentDir);
        }
        check_component(c, rules)?;
        out.push(c.to_owned());
    }
    Ok((!out.is_empty()).then_some(EntryPath(out)))
}

/// Tracks links created during one extraction so later entries can't write through them.
///
/// Lexical checks are only sound if no path passes through a symlink, so:
/// - an entry whose path (or any parent) is a link extracted earlier is refused;
/// - a symlink target is resolved lexically against the link's folder, must stay inside the
///   target, and must not pass *through* another extracted link.
///
/// The engine still re-checks on disk before each write (no-follow opens), per `CLAUDE.md`.
#[derive(Debug)]
pub struct ExtractGuard {
    rules: PathRules,
    links: HashSet<String>,
}

impl ExtractGuard {
    pub fn new(rules: PathRules) -> Self {
        ExtractGuard { rules, links: HashSet::new() }
    }

    /// True if `components` or any of its parents is a link extracted earlier.
    fn passes_link(&self, components: &[String]) -> bool {
        (1..=components.len()).any(|i| self.links.contains(&EntryPath::key(&components[..i], self.rules)))
    }

    /// Check a file or folder entry before writing it.
    pub fn check_entry(&self, path: &EntryPath) -> Result<(), EntryError> {
        if self.passes_link(&path.0) { Err(EntryError::ThroughLink) } else { Ok(()) }
    }

    /// Check a symlink entry `path -> target`; on success it is remembered as a link.
    pub fn check_symlink(&mut self, path: &EntryPath, target: &str) -> Result<(), EntryError> {
        self.check_entry(path)?;
        if target.is_empty() {
            return Err(EntryError::EmptyLink);
        }
        let parts = split_entry(target).map_err(|_| EntryError::LinkEscapes)?;
        let mut resolved: Vec<String> = path.0[..path.0.len() - 1].to_vec();
        for c in parts {
            // Walking on from (or through) another link would make the lexical result
            // meaningless. Ending *at* a link is fine: that link was checked already.
            if self.passes_link(&resolved) {
                return Err(EntryError::ThroughLink);
            }
            if c == ".." {
                if resolved.pop().is_none() {
                    return Err(EntryError::LinkEscapes);
                }
            } else {
                check_component(c, self.rules)?;
                resolved.push(c.to_owned());
            }
        }
        self.links.insert(EntryPath::key(&path.0, self.rules));
        Ok(())
    }

    /// Check a hardlink entry; its target is another entry name in the same archive.
    pub fn check_hardlink(&self, path: &EntryPath, target: &str) -> Result<EntryPath, EntryError> {
        self.check_entry(path)?;
        let t = normalize_entry(target, self.rules)?.ok_or(EntryError::EmptyLink)?;
        self.check_entry(&t)?;
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: PathRules = PathRules::WINDOWS;
    const U: PathRules = PathRules::UNIX;

    fn safe(s: &str, r: PathRules) -> String {
        safe_component(OsStr::new(s), r).into_string().unwrap()
    }

    #[test]
    fn reserved_names() {
        for n in ["CON", "con", "Nul.txt", "COM1", "lpt9.tar.gz", "AUX .txt", "COM¹", "CONOUT$"] {
            assert!(is_windows_reserved(n), "{n}");
        }
        for n in ["CONSOLE", "COM0", "COM10", "LPT", "nul_", "a.CON", ""] {
            assert!(!is_windows_reserved(n), "{n}");
        }
    }

    #[test]
    fn safe_renames() {
        assert_eq!(safe("CON.mp4", W), "CON_.mp4");
        assert_eq!(safe("nul", W), "nul_");
        assert_eq!(safe("folder.", W), "folder._");
        assert_eq!(safe("folder ", W), "folder _");
        assert_eq!(safe("photo.jpg", W), "photo.jpg");
        assert_eq!(safe("CON.mp4", U), "CON.mp4");
        assert_eq!(safe("नमस्ते 🎉.png", W), "नमस्ते 🎉.png");
    }

    #[test]
    fn stems() {
        let stem = |p: &str| output_stem(Path::new(p)).map(|s| s.to_str().unwrap().to_owned());
        assert_eq!(stem("dir/photo.jpg").as_deref(), Some("photo"));
        assert_eq!(stem("backup.tar.gz").as_deref(), Some("backup"));
        assert_eq!(stem("backup.TAR.ZST").as_deref(), Some("backup"));
        assert_eq!(stem("notes.gz").as_deref(), Some("notes"));
        assert_eq!(stem("my.holiday.png").as_deref(), Some("my.holiday"));
        assert_eq!(stem(".bashrc").as_deref(), Some(".bashrc"));
        assert_eq!(stem("noext").as_deref(), Some("noext"));
        assert_eq!(stem("/"), None);
    }

    #[test]
    fn output_naming_and_collisions() {
        let out = output_path(Path::new("/p/a.png"), "jpg", U, |_| false).unwrap();
        assert_eq!(out, Path::new("/p/a.jpg"));

        let existing = [PathBuf::from("/p/a.jpg"), PathBuf::from("/p/a (1).jpg")];
        let out = output_path(Path::new("/p/a.png"), "jpg", U, |p| existing.iter().any(|e| e == p)).unwrap();
        assert_eq!(out, Path::new("/p/a (2).jpg"));

        let out = output_path(Path::new("/p/CON.mov"), "mp4", W, |_| false).unwrap();
        assert_eq!(out, Path::new("/p/CON_.mp4"));

        // Extraction folder: no extension.
        let dir =
            free_path(Path::new("/p"), OsStr::new("stuff"), "", U, |p| p == Path::new("/p/stuff")).unwrap();
        assert_eq!(dir, Path::new("/p/stuff (1)"));

        assert_eq!(output_path(Path::new("/p/a.png"), "jpg", U, |_| true), Err(PathError::NoFreeName));
        assert_eq!(part_path(Path::new("/p/a.jpg")), Path::new("/p/a.jpg.part"));
    }

    #[test]
    fn case_insensitive_keys() {
        assert_eq!(name_key(OsStr::new("Photo.JPG"), W), OsStr::new("photo.jpg"));
        assert_eq!(name_key(OsStr::new("Photo.JPG"), U), OsStr::new("Photo.JPG"));
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_names_survive() {
        use std::os::unix::ffi::OsStrExt;
        let raw = OsStr::from_bytes(b"caf\xE9.png");
        let out = output_path(&Path::new("/p").join(raw), "jpg", W, |_| false).unwrap();
        assert_eq!(out.file_name().unwrap().as_bytes(), b"caf\xE9.jpg");
        let reserved = OsStr::from_bytes(b"CON.\xE9");
        assert_eq!(safe_component(reserved, W).as_bytes(), b"_CON.\xE9");
    }

    fn norm(s: &str, r: PathRules) -> Result<Option<String>, EntryError> {
        normalize_entry(s, r).map(|p| p.map(|p| p.display()))
    }

    #[test]
    fn entry_normalization() {
        assert_eq!(norm("a/b/c.txt", U), Ok(Some("a/b/c.txt".into())));
        assert_eq!(norm("./a//b/./c", U), Ok(Some("a/b/c".into())));
        assert_eq!(norm("dir\\file.txt", U), Ok(Some("dir/file.txt".into())));
        assert_eq!(norm("dir/", U), Ok(Some("dir".into())));
        assert_eq!(norm("./", U), Ok(None));
        assert_eq!(norm("../evil", U), Err(EntryError::ParentDir));
        assert_eq!(norm("a/../../evil", U), Err(EntryError::ParentDir));
        assert_eq!(norm("a\\..\\..\\evil", U), Err(EntryError::ParentDir));
        assert_eq!(norm("/etc/passwd", U), Err(EntryError::Absolute));
        assert_eq!(norm("\\Windows\\x", U), Err(EntryError::Absolute));
        assert_eq!(norm("C:\\Windows\\x", U), Err(EntryError::Drive));
        assert_eq!(norm("c:x", U), Err(EntryError::Drive));
        assert_eq!(norm("\\\\server\\share\\x", U), Err(EntryError::Drive));
        assert_eq!(norm("a\0b", U), Err(EntryError::Nul));
        assert_eq!(norm("docs/CON", W), Err(EntryError::Reserved("CON".into())));
        assert_eq!(norm("docs/CON", U), Ok(Some("docs/CON".into())));
        assert_eq!(norm("a/file.txt:stream", W), Err(EntryError::InvalidChar("file.txt:stream".into())));
        assert_eq!(norm("a./b", W), Err(EntryError::TrailingDotOrSpace("a.".into())));
        assert_eq!(norm("हिंदी/😀 file.txt", W), Ok(Some("हिंदी/😀 file.txt".into())));
    }

    fn ep(s: &str) -> EntryPath {
        normalize_entry(s, U).unwrap().unwrap()
    }

    #[test]
    fn symlinks_inside_are_allowed() {
        let mut g = ExtractGuard::new(U);
        assert_eq!(g.check_symlink(&ep("a/link"), "../b/file"), Ok(()));
        assert_eq!(g.check_symlink(&ep("a/self"), "."), Ok(()));
        assert_eq!(g.check_symlink(&ep("top"), "a"), Ok(()));
        assert_eq!(g.check_entry(&ep("b/file")), Ok(()));
    }

    #[test]
    fn symlink_escapes_are_refused() {
        let mut g = ExtractGuard::new(U);
        assert_eq!(g.check_symlink(&ep("link"), "/etc"), Err(EntryError::LinkEscapes));
        assert_eq!(g.check_symlink(&ep("link"), ".."), Err(EntryError::LinkEscapes));
        assert_eq!(g.check_symlink(&ep("a/link"), "../../x"), Err(EntryError::LinkEscapes));
        assert_eq!(g.check_symlink(&ep("link"), "C:\\x"), Err(EntryError::LinkEscapes));
        assert_eq!(g.check_symlink(&ep("link"), ""), Err(EntryError::EmptyLink));
    }

    #[test]
    fn write_through_links_are_refused() {
        // Classic: `link -> .` is inside, but `link2 -> link/..` would escape on disk.
        let mut g = ExtractGuard::new(U);
        g.check_symlink(&ep("dir/link"), ".").unwrap();
        assert_eq!(g.check_symlink(&ep("dir/link2"), "link/../.."), Err(EntryError::ThroughLink));
        // Writing a file through, or over, an extracted link.
        assert_eq!(g.check_entry(&ep("dir/link/passwd")), Err(EntryError::ThroughLink));
        assert_eq!(g.check_entry(&ep("dir/link")), Err(EntryError::ThroughLink));
        assert_eq!(g.check_hardlink(&ep("h"), "dir/link/x"), Err(EntryError::ThroughLink));
        assert_eq!(g.check_hardlink(&ep("h"), "../x"), Err(EntryError::ParentDir));
        assert_eq!(g.check_hardlink(&ep("h"), "dir/file"), Ok(ep("dir/file")));
    }

    #[test]
    fn link_tracking_is_case_insensitive_on_windows() {
        let mut g = ExtractGuard::new(W);
        g.check_symlink(&ep("Link"), "sub").unwrap();
        assert_eq!(g.check_entry(&ep("LINK/x")), Err(EntryError::ThroughLink));
    }
}
