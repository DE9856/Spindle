//! Explorer menu layout (`CLAUDE.md` Menus): static cascading verbs under
//! `HKCU\Software\Classes`, no admin rights, no shell extension DLL. Built here as plain data
//! from `spindle targets --dump`, so it is tested on every OS; `menu::install` writes it on
//! Windows. Windows 11 shows these under "Show more options".
//!
//! - every file type with targets: `SystemFileAssociations\.<ext>\shell\Spindle.Convert`
//!   "Convert to >" with one numbered subkey per target (numbers keep the order);
//! - archives: "Extract here", "Extract to folder";
//! - every file and folder: "Compress to >"; folders: "Convert contents > All images to > ...".
//!
//! Explorer starts one `spindle enqueue` per selected file for static verbs; the helper merges
//! menu requests that arrive together into one batch (one notification, one archive).

use spindle_core::Format;

/// One registry key under `HKCU\Software\Classes` and its string values (`""` = default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub path: String,
    pub values: Vec<(String, String)>,
}

/// Where Spindle records the verb keys it created (`HKCU\` + this), for uninstall.
pub const RECORD_KEY: &str = r"Software\Spindle";
pub const RECORD_VALUE: &str = "MenuKeys";
/// The executable and `targets --dump` the keys were made from (`menu::refresh`).
pub const RECORD_EXE: &str = "MenuExe";
pub const RECORD_DUMP: &str = "MenuDump";

fn verb(path: String, label: &str) -> Key {
    Key {
        path,
        values: vec![
            ("MUIVerb".into(), label.into()),
            ("SubCommands".into(), String::new()),
            ("MultiSelectModel".into(), "Player".into()),
        ],
    }
}

/// A leaf item: `<parent>\shell\NN<name>` labelled `label`, running `exe args "%1"`.
fn leaf(out: &mut Vec<Key>, parent: &str, n: usize, name: &str, label: &str, exe: &str, args: &str) {
    let key = format!(r"{parent}\shell\{n:02}{name}");
    out.push(Key { path: key.clone(), values: vec![("MUIVerb".into(), label.into())] });
    out.push(Key {
        path: format!(r"{key}\command"),
        values: vec![(String::new(), format!(r#""{exe}" {args} "%1""#))],
    });
}

fn upper(ext: &str) -> String {
    ext.to_ascii_uppercase()
}

fn strings(v: &serde_json::Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default()
}

/// The registry keys for `exe` (absolute path) and `dump` (`spindle targets --dump`), in
/// creation order (parents first). `top_verbs` lists the keys uninstall deletes.
pub fn layout(exe: &str, dump: &serde_json::Value) -> (Vec<Key>, Vec<String>) {
    let mut keys = Vec::new();
    let mut tops = Vec::new();
    let assoc = |ext: &str| format!(r"SystemFileAssociations\.{ext}\shell");

    // Convert to > (per extension; GIF/WebP also get their animated targets).
    let convert = dump.get("convert").and_then(|c| c.as_object());
    let animated = dump.get("animated").and_then(|c| c.as_object());
    for f in Format::ALL {
        let mut targets = convert.and_then(|c| c.get(f.mime())).map(strings).unwrap_or_default();
        for t in animated.and_then(|a| a.get(f.mime())).map(strings).unwrap_or_default() {
            if !targets.contains(&t) {
                targets.push(t);
            }
        }
        if targets.is_empty() {
            continue;
        }
        for ext in f.extensions().iter().filter(|e| !e.contains('.')) {
            let top = format!(r"{}\Spindle.Convert", assoc(ext));
            keys.push(verb(top.clone(), "Convert to"));
            for (i, t) in targets.iter().enumerate() {
                leaf(&mut keys, &top, i + 1, t, &upper(t), exe, &format!("enqueue --to {t}"));
            }
            tops.push(top);
        }
    }

    // Extract (archives).
    let extract = dump.get("extract").map(strings).unwrap_or_default();
    for f in Format::ALL.iter().filter(|f| extract.iter().any(|m| m == f.mime())) {
        for ext in f.extensions().iter().filter(|e| !e.contains('.')) {
            for (name, label, args) in [
                ("Spindle.Extract1Here", "Extract here", "enqueue --extract"),
                ("Spindle.Extract2Folder", "Extract to folder", "enqueue --extract --folder"),
            ] {
                let top = format!(r"{}\{name}", assoc(ext));
                keys.push(Key { path: top.clone(), values: vec![("MUIVerb".into(), label.into())] });
                keys.push(Key {
                    path: format!(r"{top}\command"),
                    values: vec![(String::new(), format!(r#""{exe}" {args} "%1""#))],
                });
                tops.push(top);
            }
        }
    }

    // Compress to > (every file and folder).
    let kinds = dump.get("compress").map(strings).unwrap_or_default();
    if !kinds.is_empty() {
        for base in [r"*\shell", r"Directory\shell"] {
            let top = format!(r"{base}\Spindle.Compress");
            keys.push(verb(top.clone(), "Compress to"));
            for (i, k) in kinds.iter().enumerate() {
                leaf(
                    &mut keys,
                    &top,
                    i + 1,
                    &k.replace('.', ""),
                    &upper(k),
                    exe,
                    &format!("enqueue --compress {k}"),
                );
            }
            tops.push(top);
        }
    }

    // Convert contents > All images to > ... (folders; static, so all three always show).
    let contents = dump.get("contents").and_then(|c| c.as_object());
    if let Some(contents) = contents {
        let top = r"Directory\shell\Spindle.Contents".to_owned();
        keys.push(verb(top.clone(), "Convert contents"));
        let mut n = 0;
        for (kind, label) in
            [("image", "All images to"), ("video", "All videos to"), ("audio", "All audio to")]
        {
            let targets = contents.get(kind).map(strings).unwrap_or_default();
            if targets.is_empty() {
                continue;
            }
            n += 1;
            let group = format!(r"{top}\shell\{n:02}{kind}");
            keys.push(verb(group.clone(), label));
            for (i, t) in targets.iter().enumerate() {
                let args = format!("enqueue --contents {kind} --to {t}");
                leaf(&mut keys, &group, i + 1, t, &upper(t), exe, &args);
            }
        }
        tops.push(top);
    }
    (keys, tops)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dump() -> serde_json::Value {
        json!({
            "convert": {"image/png": ["jpg", "webp"], "image/jpeg": ["png"], "audio/mpeg": ["wav"]},
            "animated": {},
            "extract": ["application/zip", "application/gzip"],
            "compress": ["zip", "tar.gz"],
            "contents": {"image": ["png", "jpg"], "video": [], "audio": ["mp3"]},
        })
    }

    fn get<'a>(keys: &'a [Key], path: &str) -> &'a Key {
        keys.iter().find(|k| k.path == path).unwrap_or_else(|| panic!("no key {path}"))
    }

    #[test]
    fn convert_menu_per_extension_including_aliases() {
        let (keys, tops) = layout(r"C:\Program Files\Spindle\spindle.exe", &dump());
        let png = get(&keys, r"SystemFileAssociations\.png\shell\Spindle.Convert");
        assert!(png.values.contains(&("MUIVerb".into(), "Convert to".into())));
        assert!(png.values.contains(&("SubCommands".into(), String::new())));
        assert!(png.values.contains(&("MultiSelectModel".into(), "Player".into())));
        let cmd = get(&keys, r"SystemFileAssociations\.png\shell\Spindle.Convert\shell\02webp\command");
        assert_eq!(cmd.values[0].1, r#""C:\Program Files\Spindle\spindle.exe" enqueue --to webp "%1""#);
        assert_eq!(
            get(&keys, r"SystemFileAssociations\.png\shell\Spindle.Convert\shell\01jpg").values[0].1,
            "JPG"
        );
        for alias in ["jpg", "jpeg", "jpe", "jfif"] {
            assert!(
                tops.contains(&format!(r"SystemFileAssociations\.{alias}\shell\Spindle.Convert")),
                "{alias}"
            );
        }
        assert!(!keys.iter().any(|k| k.path.contains(".bmp")), "no targets, no menu");
    }

    #[test]
    fn archives_compress_and_folders() {
        let (keys, tops) = layout("k.exe", &dump());
        let here = get(&keys, r"SystemFileAssociations\.zip\shell\Spindle.Extract1Here\command");
        assert_eq!(here.values[0].1, r#""k.exe" enqueue --extract "%1""#);
        assert!(tops.contains(&r"SystemFileAssociations\.tgz\shell\Spindle.Extract2Folder".to_owned()));
        assert!(!keys.iter().any(|k| k.path.contains(".tar.gz")), "double extensions can't be keys");
        let tgz = get(&keys, r"*\shell\Spindle.Compress\shell\02targz\command");
        assert_eq!(tgz.values[0].1, r#""k.exe" enqueue --compress tar.gz "%1""#);
        assert!(tops.contains(&r"Directory\shell\Spindle.Compress".to_owned()));
        let jpg = get(&keys, r"Directory\shell\Spindle.Contents\shell\01image\shell\02jpg\command");
        assert_eq!(jpg.values[0].1, r#""k.exe" enqueue --contents image --to jpg "%1""#);
        assert_eq!(get(&keys, r"Directory\shell\Spindle.Contents\shell\02audio").values[0].1, "All audio to");
        // Parents come before children (keys are created in order).
        let pos = |p: &str| keys.iter().position(|k| k.path == p).unwrap();
        assert!(
            pos(r"Directory\shell\Spindle.Contents") < pos(r"Directory\shell\Spindle.Contents\shell\01image")
        );
    }
}
