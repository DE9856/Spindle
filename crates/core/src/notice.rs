//! Desktop notification texts (`CLAUDE.md`: one per batch on success, one per failed file
//! with its one-line reason). Pure wording; `platform` shows them, `helper` decides when.

use crate::protocol::{Op, WirePath};
use crate::{ErrorCode, Format};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One notification. `reveal`: files to select in the file manager ("Open folder").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Notice {
    pub summary: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reveal: Vec<WirePath>,
    /// A failure (error icon; "Show file" reveals the input).
    #[serde(default)]
    pub error: bool,
}

/// At most this many per-file failure notifications per batch; the rest are summed up in one.
pub const MAX_FAILURE_NOTICES: usize = 5;

/// At most this many outputs are selected by "Open folder".
const MAX_REVEAL: usize = 100;

fn name(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

fn folder_name(p: &Path) -> String {
    match p.parent() {
        Some(d) if d.file_name().is_some() => name(d),
        Some(d) if !d.as_os_str().is_empty() => d.display().to_string(),
        _ => String::from("the same folder"),
    }
}

fn target_label(target: Option<&str>) -> Option<String> {
    let t = target?;
    Some(Format::from_name(t).map_or_else(|| t.to_owned(), |f| f.ext().to_owned()).to_ascii_uppercase())
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// The batch finished with `outputs` written (in job order). `total` jobs were in the batch.
/// `roots`: output folders of folder jobs ("Convert contents"); the notice names and opens
/// those instead. `None` when nothing was written (failures are reported per file).
pub fn batch_done(
    op: Op,
    target: Option<&str>,
    outputs: &[PathBuf],
    total: usize,
    roots: &[PathBuf],
    fallback: Option<&Path>,
) -> Option<Notice> {
    let first = outputs.first()?;
    let n = outputs.len();
    let summary = match (op, n) {
        (Op::Convert, 1) if total == 1 => format!("Converted {}", name(first)),
        (Op::Convert, _) if n == total => format!("{} converted", plural(n, "file", "files")),
        (Op::Convert, _) => format!("{n} of {total} files converted"),
        (Op::Extract, 1) if total == 1 => format!("Extracted {}", name(first)),
        (Op::Extract, _) if n == total => format!("{} extracted", plural(n, "archive", "archives")),
        (Op::Extract, _) => format!("{n} of {total} archives extracted"),
        (Op::Compress, 1) => format!("Created {}", name(first)),
        (Op::Compress, _) => format!("Created {n} archives"),
        (Op::Tool, _) => format!("{} done", plural(n, "file", "files")),
    };
    // Written to Downloads/Spindle because the source folder is read-only: say so.
    let moved = fallback.filter(|fb| roots.first().unwrap_or(first).starts_with(fb));
    let note = if moved.is_some() { " (the original folder is read-only)" } else { "" };
    let fb_name = |fb: &Path, below: Option<&Path>| {
        let mut s = fb.parent().map(|p| format!("{}/", name(p))).unwrap_or_default() + &name(fb);
        if let Some(rel) = below.and_then(|b| b.strip_prefix(fb).ok()).filter(|r| !r.as_os_str().is_empty()) {
            s = format!("{s}/{}", rel.display());
        }
        s
    };
    if let [root] = roots {
        let label = target_label(target).map(|t| format!("as {t} ")).unwrap_or_default();
        let place = moved.map_or_else(|| name(root), |fb| fb_name(fb, Some(root)));
        return Some(Notice {
            summary,
            body: format!("Saved {label}in {place}{note}"),
            reveal: vec![WirePath(root.clone())],
            error: false,
        });
    }
    let folder = folder_name(first);
    let same_folder = outputs.iter().all(|o| o.parent() == first.parent());
    let place = match moved {
        Some(fb) if same_folder => format!("in {}", fb_name(fb, first.parent())),
        _ if same_folder => format!("in {folder}"),
        _ => String::from("in several folders"),
    };
    let body = match (op, target_label(target)) {
        (Op::Convert, _) if n == 1 => format!("Saved {} {place}{note}", name(first)),
        (Op::Convert, Some(t)) => format!("Saved as {t} {place}{note}"),
        _ => format!("Saved {place}{note}"),
    };
    let reveal = outputs
        .iter()
        .filter(|o| o.parent() == first.parent())
        .take(MAX_REVEAL)
        .map(|o| WirePath(o.clone()))
        .collect();
    Some(Notice { summary, body, reveal, error: false })
}

fn verb(op: Op) -> &'static str {
    match op {
        Op::Convert => "convert",
        Op::Extract => "extract",
        Op::Compress => "compress",
        Op::Tool => "process",
    }
}

/// One file failed. `None` for `cancelled` (the user asked for it).
pub fn failed(op: Op, inputs: &[PathBuf], code: ErrorCode) -> Option<Notice> {
    if code == ErrorCode::Cancelled {
        return None;
    }
    let what = match inputs {
        [one] => name(one),
        [] => String::from("the file"),
        many => plural(many.len(), "item", "items"),
    };
    let reveal = inputs.first().map(|p| WirePath(p.clone())).into_iter().collect();
    Some(Notice {
        summary: format!("Couldn't {} {what}", verb(op)),
        body: code.sentence().to_owned(),
        reveal,
        error: true,
    })
}

/// `n` more failures in the batch beyond the per-file ones already shown.
pub fn more_failed(op: Op, n: usize) -> Notice {
    Notice {
        summary: format!("{n} more {} couldn't be {}", if n == 1 { "file" } else { "files" }, past(op)),
        body: String::from("See History for the reasons (spindle history)."),
        reveal: Vec::new(),
        error: true,
    }
}

fn past(op: Op) -> &'static str {
    match op {
        Op::Convert => "converted",
        Op::Extract => "extracted",
        Op::Compress => "compressed",
        Op::Tool => "processed",
    }
}

/// A menu action could not even be queued (the helper didn't start, ...).
pub fn not_queued(reason: &str) -> Notice {
    let mut chars = reason.chars();
    let body = chars.next().map(|c| c.to_uppercase().chain(chars).collect()).unwrap_or_default();
    Notice { summary: String::from("Spindle couldn't start the job"), body, reveal: Vec::new(), error: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn single_convert() {
        let n = batch_done(Op::Convert, Some("jpg"), &[p("/home/u/Pictures/a.jpg")], 1, &[], None).unwrap();
        assert_eq!(n.summary, "Converted a.jpg");
        assert_eq!(n.body, "Saved a.jpg in Pictures");
        assert_eq!(n.reveal, vec![WirePath(p("/home/u/Pictures/a.jpg"))]);
        assert!(!n.error);
    }

    #[test]
    fn batch_convert_counts_and_partial() {
        let outs = [p("/x/P/a.webp"), p("/x/P/b.webp"), p("/x/Q/c.webp")];
        let n = batch_done(Op::Convert, Some("webp"), &outs, 3, &[], None).unwrap();
        assert_eq!(n.summary, "3 files converted");
        assert_eq!(n.body, "Saved as WEBP in several folders");
        assert_eq!(n.reveal.len(), 2, "only the first output's folder is revealed");
        let n = batch_done(Op::Convert, Some("webp"), &outs[..2], 5, &[], None).unwrap();
        assert_eq!(n.summary, "2 of 5 files converted");
        assert_eq!(n.body, "Saved as WEBP in P");
        assert!(batch_done(Op::Convert, Some("webp"), &[], 5, &[], None).is_none());
    }

    #[test]
    fn archives() {
        let n = batch_done(Op::Extract, None, &[p("/d/Downloads/photos")], 1, &[], None).unwrap();
        assert_eq!((n.summary.as_str(), n.body.as_str()), ("Extracted photos", "Saved in Downloads"));
        let n = batch_done(Op::Compress, Some("zip"), &[p("/d/Docs.zip")], 1, &[], None).unwrap();
        assert_eq!((n.summary.as_str(), n.body.as_str()), ("Created Docs.zip", "Saved in d"));
    }

    #[test]
    fn folder_jobs_name_their_output_folder() {
        let outs = [p("/x/Photos (JPG)/a.jpg"), p("/x/Photos (JPG)/sub/b.jpg")];
        let n = batch_done(Op::Convert, Some("jpg"), &outs, 3, &[p("/x/Photos (JPG)")], None).unwrap();
        assert_eq!(
            (n.summary.as_str(), n.body.as_str()),
            ("2 of 3 files converted", "Saved as JPG in Photos (JPG)")
        );
        assert_eq!(n.reveal, vec![WirePath(p("/x/Photos (JPG)"))]);
        assert_eq!(not_queued("no images here").body, "No images here");
    }

    #[test]
    fn fallback_folder_is_explained() {
        let fb = p("/home/u/Downloads/Spindle");
        let n = batch_done(Op::Convert, Some("jpg"), &[fb.join("a.jpg")], 1, &[], Some(&fb)).unwrap();
        assert_eq!(n.body, "Saved a.jpg in Downloads/Spindle (the original folder is read-only)");
        let root = fb.join("Photos (JPG)");
        let n = batch_done(
            Op::Convert,
            Some("jpg"),
            &[root.join("a.jpg")],
            1,
            std::slice::from_ref(&root),
            Some(&fb),
        )
        .unwrap();
        assert_eq!(
            n.body,
            "Saved as JPG in Downloads/Spindle/Photos (JPG) (the original folder is read-only)"
        );
        let n = batch_done(Op::Convert, Some("jpg"), &[p("/x/a.jpg")], 1, &[], Some(&fb)).unwrap();
        assert_eq!(n.body, "Saved a.jpg in x");
    }

    #[test]
    fn failures() {
        let n = failed(Op::Convert, &[p("/x/a.heic")], ErrorCode::CorruptFile).unwrap();
        assert_eq!(n.summary, "Couldn't convert a.heic");
        assert_eq!(n.body, ErrorCode::CorruptFile.sentence());
        assert!(n.error);
        assert!(failed(Op::Convert, &[p("/x/a.png")], ErrorCode::Cancelled).is_none());
        let n = failed(Op::Compress, &[p("/a"), p("/b")], ErrorCode::OutOfSpace).unwrap();
        assert_eq!(n.summary, "Couldn't compress 2 items");
        assert_eq!(more_failed(Op::Convert, 3).summary, "3 more files couldn't be converted");
    }

    #[test]
    fn serde_round_trip() {
        let n = failed(Op::Extract, &[p("/x/a.zip")], ErrorCode::PasswordRequired).unwrap();
        let back: Notice = serde_json::from_str(&serde_json::to_string(&n).unwrap()).unwrap();
        assert_eq!(n, back);
    }
}
