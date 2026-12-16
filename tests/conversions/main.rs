//! Every matrix pair via the CLI: each fixture × every target `spindle` offers for it.
//!
//! Checks per pair: the expected outcome (some pairs are still `engine_missing` until their phase),
//! output detected as the target by content, dims / duration / streams by re-probe, source
//! untouched, mtime copied, no `.part` left. Extra files dropped into `tests/fixtures/` (e.g.
//! a real iPhone .heic) are picked up automatically.

#[path = "../common/mod.rs"]
mod common;

use common::{Outcome, VideoInfo, fixtures, image_dims, probe_av, spindle, spindle_env, tree, video_info};
use spindle_core::matrix::Capabilities;
use spindle_core::{Category, Detected, Format, convert_targets, detect};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Expect {
    Ok,
    /// Phase 1: no encoder / engine yet; this exact code is the only acceptable failure.
    Missing,
    /// Nothing to convert: must fail cleanly with `no_stream`.
    NoStream,
    /// A password-protected input: must fail cleanly with `password_required`.
    Password,
}

fn expect(d: Detected, target: Format) -> Expect {
    use Category::*;
    match (d.format.category(), target.category()) {
        (Image, _) if target == Format::Pdf => Expect::Missing,
        (Image, Video) => Expect::Ok, // animated image -> video (matrix offers it only for animated)
        (Image, Image) => Expect::Ok,
        (Audio, Audio) | (Video, Audio) => Expect::Ok,
        (Video, Video) => Expect::Ok, // remux, else encode (phase 3)
        // Phase 6 built-in tier, one step at a time: spreadsheets first.
        (Document, _)
            if matches!(
                (d.format, target),
                (Format::Csv, Format::Xlsx)
                    | (Format::Xlsx | Format::Xls | Format::Ods, Format::Csv)
                    | (Format::Md, Format::Html | Format::Pdf)
                    | (Format::Txt, Format::Pdf)
            ) =>
        {
            Expect::Ok
        }
        (Document, _) => Expect::Missing,
        _ => Expect::Ok,
    }
}

/// Pairs that must remux (container takes the codecs as they are): never re-encoded.
const MUST_REMUX: &[(&str, Format)] = &[
    ("clip.mp4", Format::Mkv),
    ("clip.mp4", Format::Mov),
    ("clip.mkv", Format::Mp4),
    ("clip.mov", Format::Mp4),
    ("clip.webm", Format::Mkv),
    ("clip.avi", Format::Mkv),
    ("clip.ts", Format::Mp4),
    ("clip.3gp", Format::Mp4),
    ("clip.m4v", Format::Mkv),
    ("no-audio.mp4", Format::Mkv),
];

struct Case {
    file: PathBuf,
    detected: Detected,
    target: Format,
}

fn cases() -> Vec<Case> {
    let mut out = Vec::new();
    for cat in ["images", "audio", "video", "docs"] {
        let mut files: Vec<_> =
            fs::read_dir(fixtures().join(cat)).unwrap().map(|e| e.unwrap().path()).collect();
        files.retain(|f| f.is_file()); // docs/assets/: images a Markdown file links to
        files.sort();
        for file in files {
            let bytes = fs::read(&file).unwrap();
            let detected = detect(&bytes, file.file_name())
                .unwrap_or_else(|| panic!("{}: not detected", file.display()));
            for target in convert_targets(detected, Capabilities::default()) {
                out.push(Case { file: file.clone(), detected, target });
            }
        }
    }
    out
}

/// Run one pair in a fresh folder; Err = description of what went wrong.
fn check(c: &Case) -> Result<String, String> {
    let tmp = tempfile::tempdir().unwrap();
    let name = c.file.file_name().unwrap();
    let src = tmp.path().join(name);
    fs::copy(&c.file, &src).unwrap();
    if c.detected.format == Format::Md {
        // The images Markdown files link to (report.md -> assets/chart.jpg).
        let assets = fixtures().join("docs/assets");
        fs::create_dir_all(tmp.path().join("assets")).unwrap();
        for e in fs::read_dir(&assets).unwrap() {
            let p = e.unwrap().path();
            fs::copy(&p, tmp.path().join("assets").join(p.file_name().unwrap())).unwrap();
        }
    }
    let before = fs::read(&src).unwrap();
    let mtime = fs::metadata(&src).unwrap().modified().unwrap();
    let result =
        spindle(tmp.path(), &[OsStr::new("convert"), OsStr::new("--to"), OsStr::new(c.target.ext()), name]);

    // Always: source untouched, no leftovers.
    if fs::read(&src).unwrap() != before {
        return Err("source changed".into());
    }
    if let Some(p) = tree(tmp.path()).iter().find(|p| p.ends_with(".part")) {
        return Err(format!("left {p}"));
    }
    let file_name = name.to_string_lossy();
    let must_remux = MUST_REMUX.iter().any(|(f, t)| *f == file_name && *t == c.target);
    let want = if must_remux {
        Expect::Ok
    } else if file_name == "protected.xlsx" {
        Expect::Password
    } else if file_name.starts_with("zero-length.")
        || (file_name == "no-audio.mp4" && c.target.category() == Category::Audio)
    {
        Expect::NoStream
    } else {
        expect(c.detected, c.target)
    };
    // Menus offer exactly the built pairs: `engines::built` must match this table.
    if spindle_engines::built(c.detected, c.target) != (expect(c.detected, c.target) != Expect::Missing) {
        return Err(format!("engines::built disagrees for {:?} -> {:?}", c.detected, c.target));
    }
    if must_remux && !matches!(&result, Outcome::Done { method, .. } if method == "remux") {
        return Err(format!("must remux, got {result:?}"));
    }
    let (output, method) = match (result, want) {
        (Outcome::Done { output, method }, Expect::Ok) => (output, method),
        (Outcome::Failed { code, .. }, Expect::Missing) if code == "engine_missing" => {
            if tree(tmp.path()).len() != 1 {
                return Err(format!("failed but left files: {:?}", tree(tmp.path())));
            }
            return Ok("engine_missing (expected)".into());
        }
        (Outcome::Failed { code, .. }, Expect::NoStream) if code == "no_stream" => {
            if tree(tmp.path()).len() != 1 {
                return Err(format!("failed but left files: {:?}", tree(tmp.path())));
            }
            return Ok("no_stream (expected)".into());
        }
        (Outcome::Failed { code, .. }, Expect::Password) if code == "password_required" => {
            if tree(tmp.path()).len() != 1 {
                return Err(format!("failed but left files: {:?}", tree(tmp.path())));
            }
            return Ok("password_required (expected)".into());
        }
        (Outcome::Done { method, .. }, Expect::Missing | Expect::NoStream | Expect::Password) => {
            return Err(format!("expected a refusal, got done ({method})"));
        }
        (Outcome::Failed { code, detail }, _) => return Err(format!("failed {code}: {detail}")),
    };

    // Output checks. A workbook with several sheets comes out as a folder of CSVs.
    if c.target.category() == Category::Document {
        check_document(c, &output, mtime)?;
        return Ok(method);
    }
    let out_bytes = fs::read(&output).map_err(|e| format!("output unreadable: {e}"))?;
    let got = detect(&out_bytes, output.file_name()).map(|d| d.format);
    if got != Some(c.target) {
        return Err(format!("output detected as {got:?}"));
    }
    if fs::metadata(&output).unwrap().modified().unwrap() != mtime {
        return Err("mtime not copied".into());
    }
    match c.target.category() {
        // Video -> GIF: animated, 480 px wide at most (never upscaled).
        Category::Image if c.detected.format.category() == Category::Video => {
            let animated = detect(&out_bytes, None).is_some_and(|d| d.animated);
            let Some((w, _)) = image_dims(&output) else { return Err("dims unreadable".into()) };
            if !animated || w > 480 {
                return Err(format!("GIF animated={animated} width={w}"));
            }
        }
        Category::Image => {
            let (Some(src_dims), Some(out_dims)) = (image_dims(&src), image_dims(&output)) else {
                return Err("dims unreadable".into());
            };
            let ok = if c.target == Format::Ico {
                out_dims.0.max(out_dims.1) <= 256
                    && (out_dims.0 >= src_dims.0.min(256) || out_dims.1 >= src_dims.1.min(256))
            } else {
                out_dims == src_dims
            };
            if !ok {
                return Err(format!("dims {src_dims:?} -> {out_dims:?}"));
            }
        }
        // Animated image -> video: FFmpeg can't read animated WebP, so the source duration
        // comes from FFmpeg only for GIF; WebP outputs just need a video of some length.
        Category::Video if c.detected.format == Format::WebP => {
            let Some((ov, _, od)) = probe_av(&output) else { return Err("probe failed".into()) };
            if !ov || od <= 0.0 {
                return Err(format!("video={ov} duration={od:.2}"));
            }
        }
        Category::Audio | Category::Video => {
            let (Some((sv, sa, sd)), Some((ov, oa, od))) = (probe_av(&src), probe_av(&output)) else {
                return Err("probe failed".into());
            };
            if c.target.category() == Category::Video && (sv != ov || sa != oa) {
                return Err(format!("streams video/audio {sv}/{sa} -> {ov}/{oa}"));
            }
            if c.target.category() == Category::Audio && !oa {
                return Err("no audio in output".into());
            }
            if (sd - od).abs() > 0.1 {
                return Err(format!("duration {sd:.2} -> {od:.2}"));
            }
            // Video -> video: a copied stream keeps its codec and size; an encoded one is
            // H.264 (AV1 for WebM) at the source size rounded down to even. Both keep the
            // phone rotation flag, except in AVI, which has none (known limitation: the clip
            // plays sideways; baking the rotation in would need a re-encode).
            if c.target.category() == Category::Video
                && c.detected.format.category() == Category::Video
                && let (Some(s), Some(o)) = (video_info(&src), video_info(&output))
            {
                let encoded = method.contains("video: ") && !method.contains("video: copy");
                let rotation = if c.target == Format::Avi { 0 } else { s.rotation };
                let want = if !encoded {
                    VideoInfo { rotation, ..s.clone() }
                } else {
                    let codec = if c.target == Format::WebM { "av1" } else { "h264" };
                    VideoInfo { codec: codec.into(), width: s.width & !1, height: s.height & !1, rotation }
                };
                if o != want {
                    return Err(format!("video {s:?} -> {o:?}, want {want:?} ({method})"));
                }
            }
        }
        _ => {}
    }
    Ok(method)
}

/// Every pair this build offers has at least one fixture that exercises it (cheap: no jobs).
#[test]
fn every_built_pair_has_a_fixture() {
    // No fixture can be made here: HEIC needs an HEVC encoder (x265 is GPL); a real iPhone
    // file is still to come (`design.md` open items).
    const KNOWN_GAPS: &[Format] = &[Format::Heic];
    let cases = cases();
    let mut uncovered = Vec::new();
    for f in Format::ALL.iter().filter(|f| !KNOWN_GAPS.contains(f)) {
        for animated in [false, true] {
            if animated && !matches!(f, Format::Gif | Format::WebP) {
                continue;
            }
            let d = Detected { format: *f, animated };
            for t in convert_targets(d, Capabilities::default()) {
                if spindle_engines::built(d, t) && !cases.iter().any(|c| c.detected == d && c.target == t) {
                    uncovered.push(format!(
                        "{}{} -> {}",
                        f.ext(),
                        if animated { " (animated)" } else { "" },
                        t.ext()
                    ));
                }
            }
        }
    }
    assert!(uncovered.is_empty(), "built pairs without a fixture:\n{}", uncovered.join("\n"));
}

#[test]
fn every_matrix_pair() {
    let cases = cases();
    assert!(
        cases.len() > 150,
        "only {} pairs found: fixtures missing? run scripts/make-fixtures",
        cases.len()
    );
    let results = Mutex::new(Vec::new());
    let next = Mutex::new(0usize);
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = {
                        let mut n = next.lock().unwrap();
                        *n += 1;
                        *n - 1
                    };
                    let Some(c) = cases.get(i) else { break };
                    let r = check(c);
                    results.lock().unwrap().push((i, r));
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by_key(|(i, _)| *i);
    let mut failures = Vec::new();
    let (mut ok, mut missing) = (0, 0);
    for (i, r) in &results {
        let c = &cases[*i];
        let label = format!("{} -> {}", rel(&c.file), c.target.ext());
        match r {
            Ok(m) if m.ends_with("(expected)") => missing += 1,
            Ok(_) => ok += 1,
            Err(e) => failures.push(format!("{label}: {e}")),
        }
    }
    println!(
        "{} pairs: {ok} converted, {missing} refused as expected (later phase or no stream), {} failed",
        cases.len(),
        failures.len()
    );
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

/// Document outputs: detected as the target, source mtime copied, and the content survived:
/// CSV -> XLSX is read back to CSV and compared; workbook -> CSV writes one file per
/// worksheet (a single file for one sheet, else a `Name (CSV)` folder).
fn check_document(c: &Case, output: &Path, mtime: std::time::SystemTime) -> Result<(), String> {
    let file_name = c.file.file_name().unwrap().to_string_lossy().into_owned();
    let files: Vec<PathBuf> = if output.is_dir() {
        let stem = c.file.file_stem().unwrap().to_string_lossy().into_owned();
        if output.file_name().unwrap().to_string_lossy() != format!("{stem} (CSV)") {
            return Err(format!("folder named {}", output.display()));
        }
        let mut v: Vec<PathBuf> = fs::read_dir(output).unwrap().map(|e| e.unwrap().path()).collect();
        v.sort();
        v
    } else {
        vec![output.to_path_buf()]
    };
    for f in &files {
        let bytes = fs::read(f).map_err(|e| format!("output unreadable: {e}"))?;
        let got = detect(&bytes, f.file_name()).map(|d| d.format);
        if got != Some(c.target) {
            return Err(format!("{} detected as {got:?}", f.display()));
        }
        if fs::metadata(f).unwrap().modified().unwrap() != mtime {
            return Err(format!("mtime not copied on {}", f.display()));
        }
    }
    let named = |n: &str| {
        files
            .iter()
            .find(|f| f.file_name().unwrap().to_string_lossy() == n)
            .map(|p| String::from_utf8(fs::read(p).unwrap()).unwrap_or_default())
    };
    let want_sheets = match file_name.as_str() {
        "workbook.xlsx" => 4,
        "workbook.ods" | "legacy.xls" => 2,
        _ => 1,
    };
    match c.target {
        Format::Csv if files.len() != want_sheets => Err(format!("{} CSVs, want {want_sheets}", files.len())),
        Format::Csv => {
            let expect: &[(&str, &str)] = match file_name.as_str() {
                "workbook.xlsx" => &[
                    ("Summary.csv", "\u{feff}item,qty,total\r\ntea,3,4.5\r\n00123,0.3,TRUE\r\n"),
                    ("Dates.csv", "\u{feff}2026-12-15\r\n"),
                    ("हिंदी शीट.csv", "\u{feff},,,\r\n,,,\r\n,,नमस्ते 😀,\r\n,,,42\r\n"),
                    ("Empty.csv", "\u{feff}"),
                ],
                "workbook.ods" => {
                    &[("Fruit.csv", "\u{feff}name,kg\r\nआम,2.5\r\n"), ("Notes.csv", "\u{feff}ok\r\n")]
                }
                "legacy.xls" => &[(
                    "Data.csv",
                    "\u{feff}name,code,amount,day\r\nAsha,00742,12.5,2026-12-15\r\nRavi,10115,25,2026-12-16\r\n",
                )],
                "single-sheet.xlsx" => &[("single-sheet.csv", "\u{feff}only\r\n1\r\n")],
                _ => &[],
            };
            for (name, text) in expect {
                match named(name) {
                    Some(got) if got == *text => {}
                    got => return Err(format!("{name}: {got:?}, want {text:?}")),
                }
            }
            Ok(())
        }
        Format::Xlsx => {
            // Read it back with the CSV engine and check what must survive.
            let back = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
            struct Sink(std::sync::Arc<Mutex<Vec<u8>>>);
            impl std::io::Write for Sink {
                fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(b);
                    Ok(b.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let sink = back.clone();
            let mut open = move |_: &str, _: usize| -> std::io::Result<Box<dyn std::io::Write>> {
                Ok(Box::new(Sink(sink.clone())))
            };
            let input = Box::new(fs::File::open(output).unwrap());
            spindle_engines::sheet::sheets_to_csv(
                input,
                Format::Xlsx,
                &Default::default(),
                &mut open,
                &mut |_p: f32| {},
            )
            .map_err(|e| format!("read back: {e}"))?;
            let text = String::from_utf8(back.lock().unwrap().clone()).unwrap();
            let want = match file_name.as_str() {
                "data.csv" => "\u{feff}name,score\r\nAsha,91\r\nRavi,78\r\nसीता,88\r\n",
                "german.csv" => {
                    "\u{feff}Name,Ort,Preis\r\nMüller,Köln,\"1,50\"\r\nStraße,Düsseldorf,\"2,20\"\r\n"
                }
                "unicode-tabs.csv" => "\u{feff}नाम,शहर\r\nसीता,दिल्ली\r\n",
                "ids.csv" => {
                    "\u{feff}zip,phone,card,amount,note\r\n00742,+4930123456,1234567890123456789,-12.5,=1+1\r\n"
                }
                _ => return Ok(()),
            };
            if text != want { Err(format!("read back {text:?}, want {want:?}")) } else { Ok(()) }
        }
        Format::Pdf => {
            // No PDF reader linked yet (PDFium comes in phase 9): Typst writes plain object
            // dictionaries (no object streams), so pages, images and fonts can be counted.
            let pdf = fs::read(output).unwrap();
            let text = String::from_utf8_lossy(&pdf);
            if !pdf.starts_with(b"%PDF-") || !pdf.trim_ascii_end().ends_with(b"%%EOF") {
                return Err("not a complete PDF".into());
            }
            let pages = pdf_key(&text, "/Type", "/Page");
            let images = pdf_key(&text, "/Subtype", "/Image");
            let devanagari = text.contains("NotoSansDevanagari");
            let (min_pages, want_images, want_devanagari, title) = match file_name.as_str() {
                "report.md" => (1, 1, true, Some("(Quarterly report)")), // ../ and remote: alt text
                "long.txt" => (3, 0, true, Some("(long)")),
                "long-table.md" => (40, 0, true, Some("(Inventory)")),
                "notes.txt" => (1, 0, true, Some("(notes)")),
                "notes.md" => (1, 0, false, Some("(Notes)")),
                "latin1.md" => (1, 0, false, None),
                "gfm.md" => (1, 0, true, None), // photo.png isn't next to it: alt text
                _ => (1, 0, false, None),
            };
            if pages < min_pages {
                return Err(format!("{pages} pages, want >= {min_pages}"));
            }
            if images != want_images {
                return Err(format!("{images} images, want {want_images}"));
            }
            if want_devanagari && !devanagari {
                return Err("Hindi text without the Devanagari font".into());
            }
            match title {
                Some(t) if pdf_key(&text, "/Title", t) == 0 => Err(format!("document title isn't {t}")),
                _ => Ok(()),
            }
        }
        Format::Html => {
            let page = String::from_utf8(fs::read(output).unwrap()).map_err(|_| "HTML not UTF-8")?;
            // Every page: the no-script policy in the head, before any content.
            let csp = page.find("Content-Security-Policy").ok_or("no CSP")?;
            if csp > page.find("<main>").ok_or("no <main>")? || !page.contains("default-src 'none'") {
                return Err("CSP missing or after content".into());
            }
            let want: &[&str] = match file_name.as_str() {
                "gfm.md" => &[
                    "<title>हिंदी नोट 😀</title>",
                    "<table>",
                    "<del>coffee</del>",
                    "type=\"checkbox\"",
                    "markdown-alert",
                    "footnote-definition",
                    "<img src=\"photo.png\" alt=\"photo\"",
                    "&lt;meta http-equiv=\"refresh\"",
                ],
                "latin1.md" => &["<title>Café crème</title>", "Naïve résumé."],
                "notes.md" => &["<title>Notes</title>", "<strong>two</strong>", "<code>code</code>"],
                _ => &[],
            };
            match want.iter().find(|w| !page.contains(**w)) {
                Some(missing) => Err(format!("page lacks {missing}")),
                None if page.contains("front matter") => Err("front matter shown".into()),
                None => Ok(()),
            }
        }
        _ => Ok(()),
    }
}

/// How often `name value` appears in a PDF (any whitespace between; `value` not followed by
/// more name characters, so `/Page` doesn't count `/Pages`).
fn pdf_key(pdf: &str, name: &str, value: &str) -> usize {
    pdf.match_indices(name)
        .filter(|(i, _)| {
            let rest = pdf[i + name.len()..].trim_start();
            rest.strip_prefix(value)
                .is_some_and(|after| !after.starts_with(|c: char| c.is_ascii_alphanumeric()))
        })
        .count()
}

fn rel(p: &Path) -> String {
    p.strip_prefix(fixtures()).unwrap_or(p).to_string_lossy().into_owned()
}

#[test]
fn every_fixture_is_detected_correctly() {
    // Name -> expected format, by content; guards the fixtures themselves.
    for (file, want, animated) in [
        ("images/rotated.jpg", Format::Jpeg, false),
        ("images/animated.gif", Format::Gif, true),
        ("images/animated.webp", Format::WebP, true),
        ("images/still.gif", Format::Gif, false),
        ("audio/tone.opus", Format::Opus, false),
        ("audio/tone.ogg", Format::Ogg, false),
        ("audio/tone.aac", Format::Aac, false),
        ("audio/tone.wma", Format::Wma, false),
        ("video/clip.m4v", Format::M4v, false),
        ("video/clip.3gp", Format::ThreeGp, false),
        ("video/clip.wmv", Format::Wmv, false),
        ("archives/sample.iso", Format::Iso, false),
        ("docs/data.csv", Format::Csv, false),
    ] {
        let p = fixtures().join(file);
        let d = detect(&fs::read(&p).unwrap(), p.file_name()).unwrap();
        assert_eq!((d.format, d.animated), (want, animated), "{file}");
    }
}

#[test]
fn every_archive_fixture_extracts() {
    let mut files: Vec<_> =
        fs::read_dir(fixtures().join("archives")).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    for file in files {
        let tmp = tempfile::tempdir().unwrap();
        let name = file.file_name().unwrap();
        fs::copy(&file, tmp.path().join(name)).unwrap();
        let out = spindle(tmp.path(), &[OsStr::new("extract"), name]);
        let Outcome::Done { output, .. } = out else { panic!("{}: {out:?}", rel(&file)) };
        let got = tree(&output);
        let n = name.to_string_lossy();
        if n == "notes.txt.gz" {
            assert!(output.ends_with("notes.txt") && output.is_file(), "{output:?}");
        } else if n == "loose-files.zip" {
            assert!(output.ends_with("loose-files"), "several top items -> new folder: {output:?}");
            assert!(got.contains(&"numbers.csv".to_owned()) && got.contains(&"docs/".to_owned()), "{got:?}");
        } else {
            assert!(output.ends_with("sample"), "{n}: single top folder kept: {output:?}");
            for want in ["docs/readme.txt", "docs/हिंदी नोट 😀.txt", "numbers.csv", "photo.png"]
            {
                // ISO 9660 (Rock Ridge/Joliet) keeps names; compare case-insensitively for safety.
                assert!(got.iter().any(|g| g.eq_ignore_ascii_case(want)), "{n}: missing {want} in {got:?}");
            }
        }
        assert!(!tree(tmp.path()).iter().any(|p| p.contains(".part")), "{n}: staging left");
    }
}

/// Free space via the debug-only `SPINDLE_FAKE_FREE_SPACE`: 1 GB margin + `extra` bytes.
fn with_free(extra: u64, file: &str, args: &[&str]) -> (Outcome, Vec<String>) {
    let tmp = tempfile::tempdir().unwrap();
    let name = Path::new(file).file_name().unwrap();
    fs::copy(fixtures().join(file), tmp.path().join(name)).unwrap();
    let free = (spindle_core::space::MARGIN + extra).to_string();
    let mut a: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    a.push(name);
    let out = spindle_env(tmp.path(), &a, &[("SPINDLE_FAKE_FREE_SPACE", &free)]);
    (out, tree(tmp.path()))
}

#[test]
fn out_of_space_is_refused_before_starting() {
    // photo.png is ~210 KB; estimate 3x = ~640 KB > 100 KB.
    let (out, left) = with_free(100_000, "images/photo.png", &["convert", "--to", "jpg"]);
    assert!(matches!(&out, Outcome::Failed { code, .. } if code == "out_of_space"), "{out:?}");
    assert_eq!(left, ["photo.png"]);
    let (out, left) = with_free(1_000, "archives/sample.tar.zst", &["extract"]);
    assert!(matches!(&out, Outcome::Failed { code, .. } if code == "out_of_space"), "{out:?}");
    assert_eq!(left, ["sample.tar.zst"]);
}

#[test]
fn output_that_outgrows_its_estimate_stops_at_the_margin() {
    // photo.jpg (~7 KB) -> BMP: estimate 12x = ~90 KB passes 100 KB, but the BMP is ~230 KB.
    let (out, left) = with_free(100_000, "images/photo.jpg", &["convert", "--to", "bmp"]);
    assert!(matches!(&out, Outcome::Failed { code, .. } if code == "out_of_space"), "{out:?}");
    assert_eq!(left, ["photo.jpg"], "no partial output");
    // Plenty of room: works.
    let (out, _) = with_free(10_000_000, "images/photo.jpg", &["convert", "--to", "bmp"]);
    assert!(matches!(out, Outcome::Done { .. }), "{out:?}");
}

#[test]
fn parallel_batch_finishes_every_job_with_distinct_outputs() {
    let tmp = tempfile::tempdir().unwrap();
    let mut names = Vec::new();
    for i in 0..6 {
        let n = format!("p{i}.png");
        fs::copy(fixtures().join("images/photo.png"), tmp.path().join(&n)).unwrap();
        names.push(n);
    }
    // Same stem, different source formats: both want "a.webp".
    fs::copy(fixtures().join("images/photo.png"), tmp.path().join("a.png")).unwrap();
    fs::copy(fixtures().join("images/photo.jpg"), tmp.path().join("a.jpg")).unwrap();
    names.extend(["a.png".to_owned(), "a.jpg".to_owned()]);
    let session = tempfile::tempdir().unwrap(); // private helper for this test
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_spindle"))
        .current_dir(tmp.path())
        .args(["--json", "convert", "--to", "webp"])
        .env("SPINDLE_SOCKET", session.path().join("k.sock"))
        .env("SPINDLE_STATE_DIR", session.path().join("state"))
        .env("SPINDLE_IDLE_MS", "300")
        .args(&names)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let done: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "done")
        // Outputs come back absolute (from the helper); compare names.
        .map(|v| Path::new(v["output"].as_str().unwrap()).file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(done.len(), 8, "{done:?}");
    let mut unique = done.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 8, "outputs collided: {done:?}");
    assert!(done.contains(&"a.webp".to_owned()) && done.contains(&"a (1).webp".to_owned()), "{done:?}");
    assert!(!tree(tmp.path()).iter().any(|p| p.ends_with(".part")));
}

/// Quality presets (phase 5 step 6): Balanced and Smallest on one pair per encoder family,
/// through the CLI (`--quality`), so every preset knob is accepted by its encoder. The output
/// is re-detected by content; sizes are the perf bench's job.
#[test]
fn presets_on_one_pair_per_category() {
    let pairs: [(&str, Format); 5] = [
        ("images/photo.png", Format::Jpeg),
        ("images/photo.jpg", Format::WebP),
        ("images/photo.png", Format::Avif),
        ("audio/tone.wav", Format::Flac),
        ("video/clip.avi", Format::WebM),
    ];
    let mut failures = Vec::new();
    for preset in ["balanced", "smallest"] {
        for (file, target) in pairs {
            let tmp = tempfile::tempdir().unwrap();
            let src = fixtures().join(file);
            let name = src.file_name().unwrap();
            fs::copy(&src, tmp.path().join(name)).unwrap();
            let args = [
                OsStr::new("convert"),
                OsStr::new("--quality"),
                OsStr::new(preset),
                OsStr::new("--to"),
                OsStr::new(target.ext()),
                name,
            ];
            match spindle(tmp.path(), &args) {
                Outcome::Done { output, .. } => {
                    let got = detect(&fs::read(&output).unwrap(), None).map(|d| d.format);
                    if got != Some(target) {
                        failures.push(format!("{preset} {file} -> {}: detected {got:?}", target.ext()));
                    }
                }
                other => failures.push(format!("{preset} {file} -> {}: {other:?}", target.ext())),
            }
        }
        for kind in ["zip", "7z", "tar.zst"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("docs");
            fs::create_dir(&dir).unwrap();
            for f in ["docs/notes.md", "docs/data.csv", "images/photo.png"] {
                let p = fixtures().join(f);
                fs::copy(&p, dir.join(p.file_name().unwrap())).unwrap();
            }
            let args = [
                OsStr::new("compress"),
                OsStr::new("--quality"),
                OsStr::new(preset),
                OsStr::new("--to"),
                OsStr::new(kind),
                OsStr::new("docs"),
            ];
            match spindle(tmp.path(), &args) {
                Outcome::Done { output, .. } => {
                    let d = detect(&fs::read(&output).unwrap(), None);
                    if d.is_none_or(|d| d.format.category() != Category::Archive) {
                        failures.push(format!("{preset} compress {kind}: detected {d:?}"));
                    }
                }
                other => failures.push(format!("{preset} compress {kind}: {other:?}")),
            }
        }
    }
    // A preset name the CLI doesn't know is refused before anything is queued.
    let tmp = tempfile::tempdir().unwrap();
    fs::copy(fixtures().join("images/photo.png"), tmp.path().join("photo.png")).unwrap();
    let bad = std::process::Command::new(env!("CARGO_BIN_EXE_spindle"))
        .current_dir(tmp.path())
        .args(["convert", "--quality", "tiny", "--to", "jpg", "photo.png"])
        .output()
        .unwrap();
    assert!(!bad.status.success() && String::from_utf8_lossy(&bad.stderr).contains("unknown preset"));
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}
