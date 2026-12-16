//! `spindle menu install|uninstall` and the GNOME Files extension it installs, driven by the
//! real Nautilus GI bindings (skipped when nautilus-python isn't installed). The click test
//! runs a real `spindle enqueue` against a private helper (socket + state dir).
//!
//! Linux only: on Windows `menu install` writes the user's real HKCU registry (no fake home).
#![cfg(target_os = "linux")]

#[path = "../common/mod.rs"]
mod common;

use common::fixtures;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_spindle");

/// A fake home: XDG data/cache dirs, socket and state all inside one temp dir.
struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    fn new() -> Home {
        Home { dir: tempfile::tempdir().unwrap() }
    }
    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }
    fn cmd(&self, exe: &str) -> Command {
        let mut c = Command::new(exe);
        c.env("HOME", self.dir.path())
            .env("XDG_DATA_HOME", self.p("data"))
            .env("XDG_CACHE_HOME", self.p("cache"))
            .env("SPINDLE_SOCKET", self.p("k.sock"))
            .env("SPINDLE_STATE_DIR", self.p("state"))
            .env("SPINDLE_IDLE_MS", "500")
            .env_remove("SPINDLE_EXE");
        c
    }
    fn spindle(&self, args: &[&str]) -> Output {
        self.cmd(BIN).args(args).output().unwrap()
    }
    fn extension(&self) -> PathBuf {
        self.p("data/nautilus-python/extensions/spindle_menu.py")
    }
    fn wait_idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.p("k.sock").exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn has_nautilus_python() -> bool {
    Command::new("python3")
        .args([
            "-I",
            "-c",
            "import gi; gi.require_version('Nautilus', '4.1'); from gi.repository import Nautilus",
        ])
        .output()
        .is_ok_and(|o| o.status.success())
}

fn harness(home: &Home, args: &[&str]) -> serde_json::Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/menu/harness.py");
    let o = home.cmd("python3").arg("-I").arg(script).arg(home.extension()).args(args).output().unwrap();
    assert!(o.status.success(), "harness: {}", String::from_utf8_lossy(&o.stderr));
    serde_json::from_slice(&o.stdout).unwrap()
}

#[test]
fn install_writes_extension_and_warm_cache_uninstall_removes_them() {
    let home = Home::new();
    let o = home.spindle(&["menu", "install"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("nautilus -q"));
    let src = std::fs::read_to_string(home.extension()).unwrap();
    assert!(!src.contains("@SPINDLE_EXE@"));
    let exe = Path::new(BIN).canonicalize().unwrap();
    assert!(src.contains(&serde_json::to_string(exe.to_str().unwrap()).unwrap()), "exe path written in");
    let cache: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.p("cache/spindle/menu-targets.json")).unwrap())
            .unwrap();
    assert_eq!(cache["dump"]["compress"], serde_json::json!(["zip", "7z", "tar.gz", "tar.zst"]));
    assert_eq!(cache["stamp"][0], std::fs::metadata(&exe).unwrap().len());

    let o = home.spindle(&["menu", "uninstall"]);
    assert!(o.status.success());
    assert!(!home.extension().exists() && !home.p("cache/spindle/menu-targets.json").exists());
    assert!(String::from_utf8_lossy(&home.spindle(&["menu", "uninstall"]).stdout).contains("not installed"));
}

#[test]
fn menus_by_selection() {
    if !has_nautilus_python() {
        eprintln!("skipped: nautilus-python not installed");
        return;
    }
    let home = Home::new();
    assert!(home.spindle(&["menu", "install"]).status.success());
    let m = harness(&home, &["list"]);
    let labels = |case: &str| -> Vec<String> {
        m[case].as_array().unwrap().iter().map(|i| i[0].as_str().unwrap().to_owned()).collect()
    };
    let sub = |case: &str, label: &str| -> Vec<String> {
        let item = m[case].as_array().unwrap().iter().find(|i| i[0] == label).unwrap();
        item[1].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_owned()).collect()
    };
    let archives = ["ZIP", "7Z", "TAR.GZ", "TAR.ZST"];
    assert_eq!(labels("png"), ["Convert to", "Compress to"]);
    assert_eq!(sub("png", "Convert to"), ["JPG", "WEBP", "AVIF", "TIFF", "GIF", "BMP", "ICO"], "no PDF yet");
    assert_eq!(sub("png", "Compress to"), archives);
    assert_eq!(sub("png+jpg", "Convert to"), ["WEBP", "AVIF", "TIFF", "GIF", "BMP", "ICO"], "common targets");
    assert_eq!(labels("png+mp3"), ["Compress to"], "nothing in common");
    assert_eq!(sub("alias-bmp", "Convert to")[0], "PNG", "MIME aliases resolve");
    assert_eq!(labels("zip"), ["Extract here", "Extract to \u{201c}sample/\u{201d}", "Compress to"]);
    assert_eq!(labels("targz")[1], "Extract to \u{201c}photos/\u{201d}");
    assert_eq!(labels("two-zips")[1], "Extract each to its own folder");
    assert_eq!(labels("folder"), ["Convert contents", "Compress to"]);
    assert_eq!(sub("folder", "Convert contents"), ["All images to", "All videos to", "All audio to"]);
    let deep = |case: &str, path: &[&str]| -> Vec<String> {
        let mut items = m[case].as_array().unwrap().clone();
        for label in path {
            let it = items.iter().find(|i| i[0] == *label).unwrap().clone();
            items = it[2].as_array().unwrap().clone();
        }
        items.iter().map(|i| i[0].as_str().unwrap().to_owned()).collect()
    };
    let images = deep("folder", &["Convert contents", "All images to"]);
    assert_eq!(images[..3], ["PNG", "JPG", "WEBP"]);
    assert!(!images.contains(&"PDF".to_owned()), "only built pairs");
    assert!(
        deep("folder", &["Convert contents", "All videos to"]).contains(&"MP3".to_owned()),
        "audio track"
    );
    assert_eq!(deep("folder", &["Convert contents", "All audio to"])[0], "MP3");
    assert_eq!(labels("two-folders"), ["Convert contents", "Compress to"]);
    assert_eq!(labels("folder+file"), ["Compress to"]);
    assert!(m["sftp"].as_array().unwrap().is_empty(), "hidden for non-local files");
    assert_eq!(labels("unknown"), ["Compress to"]);
    // Built-in documents (phase 6). Office pairs appear only with Office (step 5).
    assert_eq!(sub("csv", "Convert to"), ["XLSX"]);
    assert_eq!(sub("csv-alias", "Convert to"), ["XLSX"], "alias + upper-case extension");
    assert_eq!(sub("md", "Convert to"), ["HTML", "PDF"]);
    assert_eq!(sub("txt", "Convert to"), ["PDF"], ".txt offers only PDF");
    assert_eq!(labels("log"), ["Compress to"], "text/plain without .txt isn't offered");
    for case in ["xlsx", "xls-alias", "ods", "xlsx+ods"] {
        assert_eq!(sub(case, "Convert to"), ["CSV"], "{case}");
    }
    assert_eq!(sub("md+txt", "Convert to"), ["PDF"], "common target");
}

#[test]
fn clicking_convert_queues_through_the_helper_and_notifies() {
    if !has_nautilus_python() {
        eprintln!("skipped: nautilus-python not installed");
        return;
    }
    let home = Home::new();
    assert!(home.spindle(&["menu", "install"]).status.success());
    // No warm cache: the extension must build it from `spindle targets --dump` itself.
    std::fs::remove_file(home.p("cache/spindle/menu-targets.json")).unwrap();
    let png = home.p("photo.png");
    std::fs::copy(fixtures().join("images/photo.png"), &png).unwrap();
    let jpg = home.p("photo.jpg");
    let out =
        harness(&home, &["click", png.to_str().unwrap(), "FILE", "Convert to>JPG", jpg.to_str().unwrap()]);
    assert_eq!(out["output"], home.p("photo.jpg").to_str().unwrap());
    assert!(home.p("cache/spindle/menu-targets.json").exists(), "cache rebuilt");
    let log = home.p("state/notifications.jsonl");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&log).is_ok_and(|s| s.ends_with('\n')) {
        assert!(Instant::now() < deadline, "no notification");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(std::fs::read_to_string(&log).unwrap().contains("Converted photo.jpg"));
    home.wait_idle();
}

#[test]
fn convert_contents_of_a_folder() {
    if !has_nautilus_python() {
        eprintln!("skipped: nautilus-python not installed");
        return;
    }
    let home = Home::new();
    assert!(home.spindle(&["menu", "install"]).status.success());
    let dir = home.p("Holiday");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::copy(fixtures().join("images/photo.png"), dir.join("a.png")).unwrap();
    std::fs::copy(fixtures().join("images/photo.png"), dir.join("sub/b.png")).unwrap();
    let out = home.p("Holiday (WEBP)/a.webp");
    let path = "Convert contents>All images to>WEBP";
    harness(&home, &["click", dir.to_str().unwrap(), "DIR", path, out.to_str().unwrap()]);
    let log = home.p("state/notifications.jsonl");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(&log).is_ok_and(|s| s.ends_with('\n')) {
        assert!(Instant::now() < deadline, "no notification");
        std::thread::sleep(Duration::from_millis(20));
    }
    let n = std::fs::read_to_string(&log).unwrap();
    assert!(n.contains("Converted a.webp") && n.contains("Saved as WEBP in Holiday (WEBP)"), "{n}");
    assert!(!home.p("Holiday (WEBP)/sub").exists(), "top level only by default");
    home.wait_idle();
}

#[test]
fn menu_enqueue_errors_become_notifications() {
    let home = Home::new();
    // A socket path too long to bind: the helper can't start.
    let long = home.p(&"x".repeat(120));
    let o = home
        .cmd(BIN)
        .env("SPINDLE_SOCKET", &long)
        .args(["enqueue", "--to", "jpg", "a.png"])
        .output()
        .unwrap();
    assert!(!o.status.success());
    let log = std::fs::read_to_string(home.p("state/notifications.jsonl")).unwrap();
    assert!(log.contains("Spindle couldn't start the job"), "{log}");
}
