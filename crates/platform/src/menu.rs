//! File-manager menus (`spindle menu install|uninstall`). GNOME Files: a nautilus-python
//! extension in `$XDG_DATA_HOME/nautilus-python/extensions/` with the spindle path written in,
//! plus a warm copy of the `targets --dump` cache so the first right-click is instant.
//! Windows: static verbs in `HKCU\Software\Classes` (`explorer.rs`), recorded in
//! `HKCU\Software\Spindle` so uninstall removes exactly what install wrote.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
const EXTENSION: &str = include_str!("../../../integrations/nautilus/spindle_menu.py");

/// What `install` did, for the CLI to report.
#[derive(Debug)]
pub struct Installed {
    pub files: Vec<PathBuf>,
    /// Setup the user still has to do (missing nautilus-python, restart Files).
    pub notes: Vec<String>,
}

#[cfg(target_os = "linux")]
fn xdg(var: &str, fallback: &str) -> io::Result<PathBuf> {
    if let Some(d) = std::env::var_os(var).filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(d));
    }
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(fallback))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))
}

#[cfg(target_os = "linux")]
fn extension_path() -> io::Result<PathBuf> {
    Ok(xdg("XDG_DATA_HOME", ".local/share")?.join("nautilus-python/extensions/spindle_menu.py"))
}

/// Must match `_cache_path` in `spindle_menu.py`.
#[cfg(target_os = "linux")]
fn cache_path() -> io::Result<PathBuf> {
    Ok(xdg("XDG_CACHE_HOME", ".cache")?.join("spindle/menu-targets.json"))
}

/// `[size, mtime_ns]` of the binary; must match `_stamp` in `spindle_menu.py`.
#[cfg(target_os = "linux")]
fn stamp(exe: &Path) -> io::Result<[u128; 2]> {
    let m = std::fs::metadata(exe)?;
    let mtime = m.modified()?.duration_since(std::time::UNIX_EPOCH).map_err(io::Error::other)?;
    Ok([m.len().into(), mtime.as_nanos()])
}

#[cfg(target_os = "linux")]
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// Install the menu for `exe` (an absolute path). `dump` is `spindle targets --dump`.
pub fn install(exe: &Path, dump: &str) -> io::Result<Installed> {
    #[cfg(target_os = "linux")]
    {
        let exe_str = exe
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "spindle's path is not UTF-8"))?;
        // A JSON string is a valid Python string literal.
        let literal = serde_json::to_string(exe_str).map_err(io::Error::other)?;
        let source = EXTENSION.replace("\"@SPINDLE_EXE@\"", &literal);
        let ext = extension_path()?;
        write_atomic(&ext, source.as_bytes())?;
        let dump: serde_json::Value = serde_json::from_str(dump).map_err(io::Error::other)?;
        let cache = cache_path()?;
        let warm = serde_json::json!({ "stamp": stamp(exe)?, "dump": dump });
        write_atomic(&cache, warm.to_string().as_bytes())?;
        let mut notes = Vec::new();
        let python_ext = [
            "/usr/lib64/nautilus/extensions-4/libnautilus-python.so",
            "/usr/lib/nautilus/extensions-4/libnautilus-python.so",
        ];
        if !python_ext.iter().any(|p| Path::new(p).exists()) {
            notes.push(
                "GNOME Files needs nautilus-python for this menu: sudo dnf install nautilus-python".into(),
            );
        }
        notes.push("Restart GNOME Files to load it: nautilus -q".into());
        Ok(Installed { files: vec![ext, cache], notes })
    }
    #[cfg(windows)]
    {
        use crate::explorer::{RECORD_DUMP, RECORD_EXE, RECORD_KEY, RECORD_VALUE, layout};
        use crate::os::registry;
        let exe_str = exe.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "spindle's path is not valid Unicode")
        })?;
        // `canonicalize` gives `\\?\C:\...`: Explorer commands want the plain form.
        let plain;
        let exe_str = if let Some(rest) = exe_str.strip_prefix(r"\\?\UNC\") {
            plain = format!(r"\\{rest}");
            plain.as_str()
        } else {
            exe_str.strip_prefix(r"\\?\").unwrap_or(exe_str)
        };
        let dump: serde_json::Value = serde_json::from_str(dump).map_err(io::Error::other)?;
        // Formats may have changed since the last install: start from a clean slate.
        remove_recorded()?;
        let (keys, tops) = layout(exe_str, &dump);
        // Record first, so a failure halfway can still be uninstalled. The exe and dump let
        // `refresh` see later whether the keys are still current.
        registry::set(
            RECORD_KEY,
            &[
                (RECORD_VALUE.into(), tops.join("\n")),
                (RECORD_EXE.into(), exe.to_string_lossy().into_owned()),
                (RECORD_DUMP.into(), dump.to_string()),
            ],
        )?;
        for k in &keys {
            registry::set(&format!(r"Software\Classes\{}", k.path), &k.values)?;
        }
        registry::associations_changed();
        Ok(Installed {
            files: vec![PathBuf::from(format!(
                r"HKEY_CURRENT_USER\Software\Classes ({} menu entries)",
                tops.len()
            ))],
            notes: vec!["Right-click a file, then \"Show more options\" (Windows 11).".into()],
        })
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (exe, dump);
        Err(io::Error::new(io::ErrorKind::Unsupported, "no file-manager menu on this OS"))
    }
}

/// Rewrite the installed menu if what it offers changed since it was installed (Office
/// installed or removed, a new version): the helper calls this at start. Only a menu
/// installed for `exe` is touched, never in test mode (`SPINDLE_STATE_DIR`: test helpers must
/// not rewrite the user's real menu). Returns whether it rewrote anything.
pub fn refresh(exe: &Path, dump: &str) -> io::Result<bool> {
    if std::env::var_os("SPINDLE_STATE_DIR").is_some() || !is_installed() {
        return Ok(false);
    }
    let current: serde_json::Value = serde_json::from_str(dump).map_err(io::Error::other)?;
    #[cfg(target_os = "linux")]
    {
        let exe_str = exe.to_str().unwrap_or_default();
        let literal = serde_json::to_string(exe_str).map_err(io::Error::other)?;
        let ext = std::fs::read_to_string(extension_path()?)?;
        if !ext.contains(&literal) {
            return Ok(false);
        }
        let cache = cache_path()?;
        let cached: Option<serde_json::Value> =
            std::fs::read(&cache).ok().and_then(|b| serde_json::from_slice(&b).ok());
        if cached.as_ref().and_then(|c| c.get("dump")) == Some(&current) {
            return Ok(false);
        }
        // Same stamp: the extension notices the file changed and reloads it.
        let warm = serde_json::json!({ "stamp": stamp(exe)?, "dump": current });
        write_atomic(&cache, warm.to_string().as_bytes())?;
        Ok(true)
    }
    #[cfg(windows)]
    {
        use crate::explorer::{RECORD_DUMP, RECORD_EXE, RECORD_KEY};
        use crate::os::registry;
        if registry::get(RECORD_KEY, RECORD_EXE).as_deref() != exe.to_str() {
            return Ok(false);
        }
        let recorded: Option<serde_json::Value> =
            registry::get(RECORD_KEY, RECORD_DUMP).and_then(|d| serde_json::from_str(&d).ok());
        if recorded.as_ref() == Some(&current) {
            return Ok(false);
        }
        install(exe, dump).map(|_| true)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (exe, current);
        Ok(false)
    }
}

/// Delete the verb keys a previous install recorded. Returns them.
#[cfg(windows)]
fn remove_recorded() -> io::Result<Vec<PathBuf>> {
    use crate::explorer::{RECORD_KEY, RECORD_VALUE};
    use crate::os::registry;
    let mut removed = Vec::new();
    if let Some(list) = registry::get(RECORD_KEY, RECORD_VALUE) {
        for top in list.lines().filter(|l| !l.is_empty()) {
            registry::delete_tree(&format!(r"Software\Classes\{top}"))?;
            removed.push(PathBuf::from(format!(r"HKEY_CURRENT_USER\Software\Classes\{top}")));
        }
    }
    Ok(removed)
}

/// The program menu entries run: this executable, or on Windows the GUI-subsystem launcher
/// `spindlew.exe` next to it when present (no console window flashing on every click).
pub fn menu_exe() -> io::Result<PathBuf> {
    let exe = crate::own_exe()?.canonicalize()?;
    Ok(match exe.with_file_name("spindlew.exe") {
        w if cfg!(windows) && w.is_file() => w,
        _ => exe,
    })
}

/// Whether the menu is installed now (the app's Settings toggle): the GNOME Files extension
/// file, or the Explorer keys `install` recorded.
pub fn is_installed() -> bool {
    #[cfg(target_os = "linux")]
    let installed = extension_path().is_ok_and(|p| p.is_file());
    #[cfg(windows)]
    let installed = {
        use crate::explorer::{RECORD_KEY, RECORD_VALUE};
        crate::os::registry::get(RECORD_KEY, RECORD_VALUE).is_some_and(|l| !l.trim().is_empty())
    };
    #[cfg(not(any(target_os = "linux", windows)))]
    let installed = false;
    installed
}

/// Remove what `install` wrote. Returns the files removed.
pub fn uninstall() -> io::Result<Vec<PathBuf>> {
    #[cfg(target_os = "linux")]
    {
        let mut removed = Vec::new();
        for p in [extension_path()?, cache_path()?] {
            match std::fs::remove_file(&p) {
                Ok(()) => removed.push(p),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(removed)
    }
    #[cfg(windows)]
    {
        let removed = remove_recorded()?;
        crate::os::registry::delete_tree(crate::explorer::RECORD_KEY)?;
        crate::os::registry::associations_changed();
        Ok(removed)
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    Err(io::Error::new(io::ErrorKind::Unsupported, "no file-manager menu on this OS"))
}
