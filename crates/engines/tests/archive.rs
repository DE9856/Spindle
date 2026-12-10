//! Archive engine: round trips for every created format, and malicious archives built by hand
//! (tar/zip/gzip writers below) for every safety rule.

use spindle_core::paths::PathRules;
use spindle_core::safety::Caps;
use spindle_core::{ArchiveKind, ErrorCode, detect};
use spindle_engines::{EngineError, ExtractOptions, Extracted, compress, extract};
use std::ffi::OsStr;
use std::fs;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

const RULES: PathRules = PathRules::UNIX;

// ---------------------------------------------------------------------------------------
// Hand-made archive writers (so malicious entries can't be "fixed" by a real writer)
// ---------------------------------------------------------------------------------------

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// One ustar entry. `kind`: b'0' file, b'2' symlink, b'1' hardlink, b'3' char device, b'5' dir.
fn tar_entry(out: &mut Vec<u8>, name: &str, kind: u8, link: &str, data: &[u8], declared_size: Option<u64>) {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..107].copy_from_slice(b"0000644");
    h[108..115].copy_from_slice(b"0000000");
    h[116..123].copy_from_slice(b"0000000");
    let size = declared_size.unwrap_or(data.len() as u64);
    h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    h[136..147].copy_from_slice(format!("{:011o}", 1_700_000_000u64).as_bytes());
    h[156] = kind;
    h[157..157 + link.len()].copy_from_slice(link.as_bytes());
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|b| *b as u32).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    out.extend_from_slice(&h);
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
}

fn tar(entries: &[(&str, u8, &str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, kind, link, data) in entries {
        tar_entry(&mut out, name, *kind, link, data, None);
    }
    out.extend_from_slice(&[0; 1024]);
    out
}

/// Stored (uncompressed) ZIP with raw entry names.
fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let (mut out, mut central) = (Vec::new(), Vec::new());
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let fixed = |sig: u32, central: bool| {
            let mut v = sig.to_le_bytes().to_vec();
            if central {
                v.extend_from_slice(&20u16.to_le_bytes()); // made by
            }
            for x in [20u16, 0, 0, 0, 0x21] {
                v.extend_from_slice(&x.to_le_bytes()); // needed, flags, method, time, date
            }
            v.extend_from_slice(&crc.to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(name.len() as u16).to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes()); // extra
            v
        };
        out.extend(fixed(0x0403_4b50, false));
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend(fixed(0x0201_4b50, true));
        for x in [0u16, 0, 0] {
            central.extend_from_slice(&x.to_le_bytes()); // comment, disk, internal attr
        }
        central.extend_from_slice(&0u32.to_le_bytes()); // external attr
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    for x in [0u16, 0, entries.len() as u16, entries.len() as u16] {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// gzip with one stored deflate block.
fn gzip(data: &[u8]) -> Vec<u8> {
    let mut v = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    v.push(1);
    v.extend_from_slice(&(data.len() as u16).to_le_bytes());
    v.extend_from_slice(&(!(data.len() as u16)).to_le_bytes());
    v.extend_from_slice(data);
    v.extend_from_slice(&crc32(data).to_le_bytes());
    v.extend_from_slice(&(data.len() as u32).to_le_bytes());
    v
}

// ---------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------

struct Run {
    tmp: tempfile::TempDir,
    result: Result<Extracted, EngineError>,
}

impl Run {
    fn dest(&self) -> std::path::PathBuf {
        self.tmp.path().join("out")
    }
    fn code(&self) -> ErrorCode {
        self.result.as_ref().map(|_| ()).unwrap_err().code
    }
    fn ok(&self) -> &Extracted {
        self.result.as_ref().unwrap_or_else(|e| panic!("extract failed: {e}"))
    }
    /// The temp root must hold only `out/` — nothing escaped.
    fn assert_contained(&self) {
        let names: Vec<_> = fs::read_dir(self.tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["out"], "something was written outside the target");
    }
}

fn run_caps(bytes: Vec<u8>, name: &str, caps: Caps) -> Run {
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    fs::create_dir(&dest).unwrap();
    let detected = detect(&bytes, Some(OsStr::new(name))).expect("detected");
    let opts = ExtractOptions {
        caps,
        rules: RULES,
        raw_name: OsStr::new("data"),
        password: None,
        disk_limit: None,
        cancel: None,
    };
    let result = extract(Box::new(Cursor::new(bytes)), detected, &dest, &opts, &mut |_| {});
    Run { tmp, result }
}

fn run(bytes: Vec<u8>, name: &str) -> Run {
    run_caps(bytes, name, Caps::default())
}

fn list(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
            let m = fs::symlink_metadata(&p).unwrap();
            if m.file_type().is_symlink() {
                out.push(format!("{rel} -> {}", fs::read_link(&p).unwrap().display()));
            } else if m.is_dir() {
                out.push(format!("{rel}/"));
                walk(base, &p, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

fn pack(inputs: &[std::path::PathBuf], kind: ArchiveKind) -> Vec<u8> {
    let out = tempfile::tempfile().unwrap();
    let mut back = out.try_clone().unwrap();
    compress(inputs, kind, Box::new(out), &mut |_| {}).unwrap_or_else(|e| panic!("{kind:?}: {e}"));
    let mut bytes = Vec::new();
    back.seek(SeekFrom::Start(0)).unwrap();
    back.read_to_end(&mut bytes).unwrap();
    bytes
}

/// A small tree with Unicode names, an empty folder, a symlink and an executable.
fn sample_tree(root: &Path) -> std::path::PathBuf {
    let top = root.join("Photos");
    fs::create_dir_all(top.join("sub")).unwrap();
    fs::create_dir(top.join("empty")).unwrap();
    fs::write(top.join("a.txt"), "hello ".repeat(1000)).unwrap();
    fs::write(top.join("sub/b.bin"), (0..=255u8).cycle().take(70_000).collect::<Vec<_>>()).unwrap();
    fs::write(top.join("हिंदी 😀.txt"), "नमस्ते").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::os::unix::fs::symlink("a.txt", top.join("link")).unwrap();
        fs::write(top.join("run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(top.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    top
}

// ---------------------------------------------------------------------------------------
// Round trips
// ---------------------------------------------------------------------------------------

#[test]
fn round_trip_every_created_format() {
    let src = tempfile::tempdir().unwrap();
    let top = sample_tree(src.path());
    let expected = list(src.path());
    for kind in ArchiveKind::ALL {
        let bytes = pack(std::slice::from_ref(&top), *kind);
        let name = format!("x.{}", kind.ext());
        let r = run(bytes, &name);
        let x = r.ok();
        let mut got = list(&r.dest());
        if *kind == ArchiveKind::SevenZ {
            // libarchive's 7z writer stores symlinks as small files holding the target.
            got.retain(|l| !l.starts_with("Photos/link"));
            let mut exp = expected.clone();
            exp.retain(|l| !l.starts_with("Photos/link"));
            assert_eq!(got, exp, "{kind:?}");
        } else {
            assert_eq!(got, expected, "{kind:?}");
        }
        assert_eq!(
            fs::read(r.dest().join("Photos/sub/b.bin")).unwrap(),
            fs::read(top.join("sub/b.bin")).unwrap()
        );
        assert_eq!(fs::read_to_string(r.dest().join("Photos/हिंदी 😀.txt")).unwrap(), "नमस्ते", "{kind:?}");
        assert!(x.files >= if cfg!(unix) { 4 } else { 3 }, "{kind:?}: {x:?}");
        #[cfg(unix)]
        if *kind != ArchiveKind::SevenZ {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(r.dest().join("Photos/run.sh")).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "{kind:?}: exec bit kept");
        }
        r.assert_contained();
    }
}

/// Local-header offset of the entry whose name ends the given bytes.
fn zip_local_header(z: &[u8], name: &[u8]) -> usize {
    let mut i = 0;
    while let Some(pos) = z[i..].windows(4).position(|w| w == b"PK\x03\x04") {
        let at = i + pos;
        let len = u16::from_le_bytes([z[at + 26], z[at + 27]]) as usize;
        if &z[at + 30..at + 30 + len] == name {
            return at;
        }
        i = at + 4;
    }
    panic!("entry not found");
}

#[test]
fn zip_stores_compressed_files_and_flags_utf8() {
    let src = tempfile::tempdir().unwrap();
    let top = src.path().join("d");
    fs::create_dir(&top).unwrap();
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend(std::iter::repeat_n(0u8, 5000));
    fs::write(top.join("pic.png"), &png).unwrap();
    fs::write(top.join("नोट.txt"), "x".repeat(5000)).unwrap();
    let z = pack(&[top], ArchiveKind::Zip);
    let method = |at: usize| u16::from_le_bytes([z[at + 8], z[at + 9]]);
    let flags = |at: usize| u16::from_le_bytes([z[at + 6], z[at + 7]]);
    assert_eq!(method(zip_local_header(&z, b"d/pic.png")), 0, "PNG stored");
    let txt = zip_local_header(&z, "d/नोट.txt".as_bytes());
    assert_eq!(method(txt), 8, "text deflated");
    assert_ne!(flags(txt) & 0x0800, 0, "UTF-8 name flag set (Windows Explorer shows it right)");
}

#[test]
fn bare_gzip_becomes_one_file() {
    let r = run(gzip(b"plain text inside"), "notes.txt.gz");
    assert!(r.ok().raw);
    assert_eq!(fs::read(r.dest().join("data")).unwrap(), b"plain text inside");
}

#[test]
fn duplicate_entries_later_wins() {
    let t = tar(&[("f.txt", b'0', "", b"old"), ("f.txt", b'0', "", b"new")]);
    let r = run(t, "x.tar");
    r.ok();
    assert_eq!(fs::read(r.dest().join("f.txt")).unwrap(), b"new");
}

// ---------------------------------------------------------------------------------------
// Malicious archives
// ---------------------------------------------------------------------------------------

#[test]
fn path_escapes_refuse_the_archive() {
    for (bytes, name) in [
        (tar(&[("ok.txt", b'0', "", b"x"), ("../evil.txt", b'0', "", b"x")]), "a.tar"),
        (tar(&[("/tmp/abs.txt", b'0', "", b"x")]), "a.tar"),
        (tar(&[("a/../../evil.txt", b'0', "", b"x")]), "a.tar"),
        (zip(&[("..\\evil.txt", b"x")]), "a.zip"),
        (zip(&[("C:\\Windows\\evil.txt", b"x")]), "a.zip"),
        (zip(&[("/etc/evil", b"x")]), "a.zip"),
    ] {
        let r = run(bytes, name);
        assert_eq!(r.code(), ErrorCode::SafetyRefused, "{:?}", r.result);
        r.assert_contained();
    }
}

#[test]
fn symlinks_pointing_outside_are_skipped() {
    let t = tar(&[
        ("link", b'2', "/etc", b""),
        ("up", b'2', "../../outside", b""),
        ("link/passwd", b'0', "", b"mine"),
    ]);
    let r = run(t, "a.tar");
    let x = r.ok();
    assert_eq!(x.skipped, 2);
    // `link` became a plain folder inside the target; /etc untouched.
    assert_eq!(list(&r.dest()), ["link/", "link/passwd"]);
    r.assert_contained();
}

#[test]
fn writing_through_a_link_refuses_the_archive() {
    let t = tar(&[("dir/l", b'2', ".", b""), ("dir/l/x", b'0', "", b"x")]);
    let r = run(t, "a.tar");
    assert_eq!(r.code(), ErrorCode::SafetyRefused);
    let t = tar(&[("l", b'2', "sub", b""), ("l2", b'2', "l/../..", b"")]);
    assert_eq!(run(t, "a.tar").code(), ErrorCode::SafetyRefused);
    let t = tar(&[("h", b'1', "../etc/passwd", b"")]);
    assert_eq!(run(t, "a.tar").code(), ErrorCode::SafetyRefused);
}

#[test]
fn devices_are_never_created() {
    let t = tar(&[("dev", b'3', "", b""), ("ok.txt", b'0', "", b"x")]);
    let r = run(t, "a.tar");
    assert_eq!(r.ok().skipped, 1);
    assert_eq!(list(&r.dest()), ["ok.txt"]);
}

#[test]
fn hardlinks_inside_work() {
    let t = tar(&[("a.txt", b'0', "", b"shared"), ("b.txt", b'1', "a.txt", b"")]);
    let r = run(t, "a.tar");
    r.ok();
    assert_eq!(fs::read(r.dest().join("b.txt")).unwrap(), b"shared");
}

#[test]
fn declared_huge_entry_is_refused_before_writing() {
    let mut t = Vec::new();
    // 8 GB declared (fits ustar's 11 octal digits) against a 1 GB cap; only 4 bytes present.
    tar_entry(&mut t, "big.bin", b'0', "", b"tiny", Some(8_000_000_000));
    let r = run_caps(t, "a.tar", Caps { max_total_bytes: 1_000_000_000, ..Caps::default() });
    assert_eq!(r.code(), ErrorCode::SafetyRefused, "{:?}", r.result);
    assert!(list(&r.dest()).is_empty());
}

#[test]
fn entry_count_cap() {
    let caps = Caps { max_entries: 5, ..Caps::default() };
    let names: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
    let entries: Vec<(&str, u8, &str, &[u8])> =
        names.iter().map(|n| (n.as_str(), b'0', "", &b"x"[..])).collect();
    assert_eq!(run_caps(tar(&entries), "a.tar", caps).code(), ErrorCode::SafetyRefused);

    // ZIP: refused by the header pre-check, before anything is written.
    let zentries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
    let r = run_caps(zip(&zentries), "a.zip", caps);
    assert_eq!(r.code(), ErrorCode::SafetyRefused);
    assert!(list(&r.dest()).is_empty(), "pre-check refuses before writing");
}

#[test]
fn zip_declared_total_cap_is_prechecked() {
    let caps = Caps { max_total_bytes: 100, ..Caps::default() };
    let r = run_caps(zip(&[("a", &[1u8; 80][..]), ("b", &[2u8; 80][..])]), "a.zip", caps);
    assert_eq!(r.code(), ErrorCode::SafetyRefused);
    assert!(list(&r.dest()).is_empty());
}

#[test]
fn compression_bombs_stop_while_streaming() {
    let src = tempfile::tempdir().unwrap();
    let zeros = src.path().join("zeros.bin");
    fs::write(&zeros, vec![0u8; 4_000_000]).unwrap();
    let caps = Caps { ratio_floor_bytes: 1_000_000, max_ratio: 50.0, ..Caps::default() };
    for kind in [ArchiveKind::TarZst, ArchiveKind::TarGz, ArchiveKind::SevenZ, ArchiveKind::Zip] {
        let bytes = pack(std::slice::from_ref(&zeros), kind);
        let r = run_caps(bytes, &format!("bomb.{}", kind.ext()), caps);
        assert_eq!(r.code(), ErrorCode::SafetyRefused, "{kind:?}: {:?}", r.result);
    }
    // Total cap catches it too, with lying/absent headers.
    let caps = Caps { max_total_bytes: 1_000_000, ..Caps::default() };
    let r = run_caps(pack(&[zeros], ArchiveKind::TarZst), "bomb.tar.zst", caps);
    assert_eq!(r.code(), ErrorCode::SafetyRefused);
}

#[test]
fn disk_limit_gives_out_of_space() {
    let src = tempfile::tempdir().unwrap();
    let f = src.path().join("big.bin");
    fs::write(&f, (0..=255u8).cycle().take(300_000).collect::<Vec<_>>()).unwrap();
    for kind in [ArchiveKind::Zip, ArchiveKind::TarZst] {
        let bytes = pack(std::slice::from_ref(&f), kind);
        let tmp = tempfile::tempdir().unwrap();
        let detected = detect(&bytes, None).unwrap();
        let opts = ExtractOptions {
            caps: Caps::default(),
            rules: RULES,
            raw_name: OsStr::new("data"),
            password: None,
            disk_limit: Some(100_000),
            cancel: None,
        };
        let e = extract(Box::new(Cursor::new(bytes)), detected, tmp.path(), &opts, &mut |_| {}).unwrap_err();
        assert_eq!(e.code, ErrorCode::OutOfSpace, "{kind:?}: {e}");
    }
}

#[test]
fn cancel_keeps_finished_entries_and_drops_the_partial_one() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let entries: Vec<(String, Vec<u8>)> =
        (0..5).map(|i| (format!("f{i}.bin"), vec![i as u8; 600_000])).collect();
    let refs: Vec<(&str, u8, &str, &[u8])> =
        entries.iter().map(|(n, d)| (n.as_str(), b'0', "", d.as_slice())).collect();
    let t = tar(&refs);
    let tmp = tempfile::tempdir().unwrap();
    let flag = AtomicBool::new(false);
    /// Cancels once half the archive has been read.
    struct CancelAfter<'a>(&'a AtomicBool);
    impl spindle_engines::Progress for CancelAfter<'_> {
        fn percent(&mut self, p: f32) {
            if p >= 50.0 {
                self.0.store(true, Ordering::Relaxed);
            }
        }
    }
    let opts = ExtractOptions {
        caps: Caps::default(),
        rules: RULES,
        raw_name: OsStr::new("data"),
        password: None,
        disk_limit: None,
        cancel: Some(&flag),
    };
    let detected = detect(&t, None).unwrap();
    let e =
        extract(Box::new(Cursor::new(t)), detected, tmp.path(), &opts, &mut CancelAfter(&flag)).unwrap_err();
    assert_eq!(e.code, ErrorCode::Cancelled);
    let kept = list(tmp.path());
    assert!(!kept.is_empty() && kept.len() < 5, "{kept:?}");
    for f in &kept {
        assert_eq!(fs::metadata(tmp.path().join(f)).unwrap().len(), 600_000, "{f}: only complete files kept");
    }
    // A tar has no index: the count kept, no total.
    assert!(e.detail.ends_with(&format!("kept {} files", kept.len())), "{}", e.detail);
}

/// ZIP (central index): the cancel detail says "N of M" (History and the Queue show it).
#[test]
fn cancelled_zip_says_how_many_of_how_many() {
    use std::sync::atomic::AtomicBool;
    let src = tempfile::tempdir().unwrap();
    let top = sample_tree(src.path());
    let total = list(&top).iter().filter(|e| !e.ends_with('/') && !e.contains(" -> ")).count();
    let zip = pack(&[top], ArchiveKind::Zip);
    let tmp = tempfile::tempdir().unwrap();
    let flag = AtomicBool::new(true); // cancelled before the first entry
    let opts = ExtractOptions {
        caps: Caps::default(),
        rules: RULES,
        raw_name: OsStr::new("data"),
        password: None,
        disk_limit: None,
        cancel: Some(&flag),
    };
    let detected = detect(&zip, None).unwrap();
    let e = extract(Box::new(Cursor::new(zip)), detected, tmp.path(), &opts, &mut |_| {}).unwrap_err();
    assert_eq!(e.code, ErrorCode::Cancelled);
    assert!(e.detail.ends_with(&format!("kept 0 of {total} files")), "{}", e.detail);
}

#[test]
fn corrupt_archives_are_corrupt_file() {
    let src = tempfile::tempdir().unwrap();
    let top = sample_tree(src.path());
    let gz = pack(&[top], ArchiveKind::TarGz);
    assert_eq!(run(gz[..gz.len() / 2].to_vec(), "half.tar.gz").code(), ErrorCode::CorruptFile);
    let mut junk = b"PK\x03\x04".to_vec();
    junk.extend_from_slice(&[0xAB; 300]);
    assert_eq!(run(junk, "junk.zip").code(), ErrorCode::CorruptFile);
    let mut junk7z = vec![0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
    junk7z.extend_from_slice(&[0x11; 300]);
    assert_eq!(run(junk7z, "junk.7z").code(), ErrorCode::CorruptFile);
}
