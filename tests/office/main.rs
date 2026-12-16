//! Office documents through Microsoft Office (Windows, `PLAN.md` step 6): every Office pair
//! this machine's Office can do, protected and corrupt files, Office killed mid-job (retried
//! with a fresh Office), Office quitting after `office_idle_s`, and macros staying off.
//! Skipped where Office isn't installed. One test, run in order: PowerPoint has a single
//! instance, which parallel helpers would share.

#[path = "../common/mod.rs"]
mod common;

use common::fixtures;
use serde_json::Value;
use spindle_core::{Capabilities, Detected, DocGroup, Format, OfficeApp, convert_targets, detect};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

#[derive(Debug)]
enum Outcome {
    Done(PathBuf),
    Failed(String, String),
}

/// One helper (private socket + state), Office allowed (`SPINDLE_OFFICE=auto`).
struct Session {
    dir: tempfile::TempDir,
    work: tempfile::TempDir,
    env: Vec<(String, String)>,
}

impl Session {
    fn new(extra: &[(&str, &str)]) -> Session {
        let dir = tempfile::tempdir().unwrap();
        let mut env: Vec<(String, String)> = vec![
            ("SPINDLE_SOCKET".into(), dir.path().join("k.sock").to_string_lossy().into_owned()),
            ("SPINDLE_STATE_DIR".into(), dir.path().join("state").to_string_lossy().into_owned()),
            ("SPINDLE_IDLE_MS".into(), "20000".into()),
            ("SPINDLE_OFFICE".into(), "auto".into()),
        ];
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Session { dir, work: tempfile::tempdir().unwrap(), env }
    }

    fn settings(&self, json: &str) {
        let config = self.dir.path().join("state").join("config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("settings.json"), json).unwrap();
    }

    fn copy(&self, fixture: &str) -> String {
        let name = Path::new(fixture).file_name().unwrap().to_string_lossy().into_owned();
        std::fs::copy(fixtures().join(fixture), self.work.path().join(&name)).unwrap();
        name
    }

    fn convert(&self, file: &str, to: &str) -> Outcome {
        let out = Command::new(env!("CARGO_BIN_EXE_spindle"))
            .current_dir(self.work.path())
            .args(["--json", "convert", "--to", to, file])
            .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let last = stdout
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .rfind(|v| matches!(v["type"].as_str(), Some("done" | "failed")))
            .unwrap_or_else(|| {
                panic!("{file} -> {to}: no result; {stdout} {}", String::from_utf8_lossy(&out.stderr))
            });
        match last["type"].as_str() {
            Some("done") => Outcome::Done(self.work.path().join(last["output"].as_str().unwrap())),
            _ => Outcome::Failed(
                last["code"].as_str().unwrap_or("").into(),
                last["detail"].as_str().unwrap_or("").into(),
            ),
        }
    }
}

fn office_processes(app: OfficeApp) -> usize {
    let exe = match app {
        OfficeApp::Word => "WINWORD.EXE",
        OfficeApp::Excel => "EXCEL.EXE",
        _ => "POWERPNT.EXE",
    };
    let out = Command::new("tasklist").args(["/FI", &format!("IMAGENAME eq {exe}"), "/NH"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).lines().filter(|l| l.to_ascii_uppercase().starts_with(exe)).count()
}

/// The output is really `target`: detected by content like any input.
fn check_output(path: &Path, target: Format) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let head = &bytes[..bytes.len().min(64 * 1024)];
    let got = detect(head, path.file_name()).map(|d| d.format);
    if got != Some(target) {
        return Err(format!("output detected as {got:?}, want {target:?} ({} bytes)", bytes.len()));
    }
    Ok(())
}

#[test]
fn office_documents() {
    if !cfg!(windows) {
        eprintln!("skipped: Microsoft Office is Windows-only (LibreOffice: step 7)");
        return;
    }
    let installed =
        spindle_platform::office().clone().restricted(spindle_core::office::OfficeChoice::MsOffice);
    let caps = installed.capabilities();
    if caps == Capabilities::NONE {
        eprintln!("skipped: Microsoft Office not installed");
        return;
    }
    let mut failures = Vec::new();

    // 1. Every Office pair, each input fixture to each target its app writes.
    let s = Session::new(&[]);
    let inputs = [
        "docs/report.docx",
        "docs/report.odt",
        "docs/letter.rtf",
        "docs/workbook.xlsx",
        "docs/workbook.ods",
        "docs/legacy.xls",
        "docs/deck.pptx",
        "docs/deck.odp",
    ];
    let mut pairs = 0;
    for fixture in inputs {
        let file = s.copy(fixture);
        let bytes = std::fs::read(fixtures().join(fixture)).unwrap();
        let d: Detected = detect(&bytes[..bytes.len().min(64 * 1024)], Some(file.as_ref())).unwrap();
        if DocGroup::of(d.format).and_then(|g| installed.engine(g)).is_none() {
            eprintln!("{fixture}: its Office app isn't installed, skipped");
            continue;
        }
        for t in convert_targets(d, caps) {
            if spindle_core::matrix::builtin_document(d.format, t) {
                continue; // built-in (CSV): the conversions suite covers it
            }
            pairs += 1;
            let started = Instant::now();
            match s.convert(&file, t.ext()) {
                Outcome::Done(out) => {
                    if let Err(e) = check_output(&out, t) {
                        failures.push(format!("{fixture} -> {}: {e}", t.ext()));
                    }
                    println!("{fixture} -> {}: {} ms", t.ext(), started.elapsed().as_millis());
                }
                Outcome::Failed(code, detail) => {
                    failures.push(format!("{fixture} -> {}: {code} ({detail})", t.ext()))
                }
            }
        }
    }
    assert!(pairs >= 10, "only {pairs} Office pairs ran");

    // 2. Protected and damaged files fail with the right code, without a dialog (a dialog
    //    would hang until the job timeout).
    for (fixture, to, want) in [
        ("docs/protected.docx", "pdf", "password_required"),
        ("docs/protected.xlsx", "pdf", "password_required"),
        ("docs/protected.pptx", "pdf", "password_required"),
        ("docs/corrupt.docx", "pdf", "corrupt_file"),
    ] {
        let file = s.copy(fixture);
        let started = Instant::now();
        match s.convert(&file, to) {
            Outcome::Failed(code, _) if code == want => {}
            other => failures.push(format!("{fixture}: {other:?}, want {want}")),
        }
        if started.elapsed() > Duration::from_secs(60) {
            failures.push(format!("{fixture}: took {:?} (a dialog?)", started.elapsed()));
        }
    }

    // 3. Macros stay off: AutoOpen would write a marker next to the document.
    if fixtures().join("docs/macro.docm").exists() {
        let file = s.copy("docs/macro.docm");
        let _ = s.convert(&file, "pdf");
        if s.work.path().join("spindle-macro-ran.txt").exists() {
            failures.push("macro.docm: AutoOpen ran".into());
        }
    } else {
        eprintln!("macro check skipped: no docs/macro.docm (see scripts/make-office-fixtures.ps1)");
    }
    drop(s);

    // 4. Office killed mid-job: the host exits as a crash and the helper retries once with
    //    a fresh Office.
    if installed.word {
        let marker = tempfile::tempdir().unwrap();
        let m = marker.path().join("killed");
        let s = Session::new(&[("SPINDLE_WORKER_TEST", &format!("office-kill-once:{}", m.display()))]);
        let file = s.copy("docs/report.docx");
        match s.convert(&file, "pdf") {
            Outcome::Done(out) => {
                if let Err(e) = check_output(&out, Format::Pdf) {
                    failures.push(format!("after a killed Word: {e}"));
                }
            }
            other => failures.push(format!("after a killed Word: {other:?}, want a retried success")),
        }
        if !m.exists() {
            failures.push("kill-once hook didn't run".into());
        }
    }

    // 5. Office quits after `office_idle_s` without jobs (here 5 s), helper still running.
    if installed.word {
        let s = Session::new(&[("SPINDLE_IDLE_MS", "120000")]);
        s.settings(r#"{"office_idle_s": 5}"#);
        let before = office_processes(OfficeApp::Word);
        let file = s.copy("docs/report.docx");
        let _ = s.convert(&file, "pdf");
        let warm = office_processes(OfficeApp::Word);
        let deadline = Instant::now() + Duration::from_secs(45);
        while office_processes(OfficeApp::Word) > before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(500));
        }
        let after = office_processes(OfficeApp::Word);
        if warm <= before || after > before {
            failures.push(format!("Word processes: {before} before, {warm} warm, {after} after idle"));
        }
    }

    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
