//! The Convert screen's list (no Slint, no I/O beyond "is this a folder": unit-tested on its
//! own). Each dropped path becomes a row with the actions this build offers for it; Start
//! turns the rows into `enqueue` requests.
//!
//! Types come from the file name, like the menus (`targets --dump`) and the helper's
//! `targets{path}`: the app never opens user files (Hard rules). The worker still detects by
//! content and fails a file whose name lies.

use spindle_core::matrix::can_extract;
use spindle_core::protocol::{JobSpec, Op, WirePath};
use spindle_core::{Category, Detected, Format};
use std::path::{Path, PathBuf};

/// Conversion targets this build produces for `d` (`spindle`'s `offered`: matrix pairs with an
/// engine), passed in because the app crate doesn't link the engines.
pub type Offer = fn(Detected) -> Vec<Format>;

/// What a file row can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Convert(Format),
    /// Extract here (smart: a single top folder is kept, else a new folder).
    ExtractHere,
    /// Extract into a new folder named after the archive.
    ExtractFolder,
}

impl Action {
    pub fn label(self) -> String {
        match self {
            Action::Convert(f) => f.ext().to_ascii_uppercase(),
            Action::ExtractHere => "Extract here".into(),
            Action::ExtractFolder => "Extract to folder".into(),
        }
    }
}

/// Folder rows: "convert every <category> file in it to <target>".
#[derive(Debug, Clone, PartialEq)]
pub struct Contents {
    pub category: Category,
    pub targets: Vec<Format>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// `format` from the name; `actions` empty = nothing Spindle can do with it.
    File {
        format: Option<Format>,
        actions: Vec<Action>,
    },
    Folder {
        contents: Vec<Contents>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub path: PathBuf,
    pub kind: Kind,
    /// Index into `actions` (file) or into the chosen category's `targets` (folder).
    pub choice: usize,
    /// Folder: index into `contents`.
    pub category: usize,
    /// Folder: include subfolders.
    pub recursive: bool,
}

impl Item {
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.to_string_lossy().into_owned())
    }

    pub fn is_folder(&self) -> bool {
        matches!(self.kind, Kind::Folder { .. })
    }

    /// Short type line: "PNG image", "Folder", "Unsupported file".
    pub fn kind_label(&self) -> String {
        match &self.kind {
            Kind::Folder { .. } => "Folder".into(),
            Kind::File { format: Some(f), actions } if !actions.is_empty() => {
                format!("{} {}", f.ext().to_ascii_uppercase(), category_noun(f.category()))
            }
            Kind::File { format: Some(f), .. } => {
                format!("{}: not supported yet", f.ext().to_ascii_uppercase())
            }
            Kind::File { format: None, .. } => "Unsupported file type".into(),
        }
    }

    /// Labels for the row's main dropdown (file: actions; folder: targets of the category).
    pub fn choices(&self) -> Vec<String> {
        match &self.kind {
            Kind::File { actions, .. } => actions.iter().map(|a| a.label()).collect(),
            Kind::Folder { contents } => contents
                .get(self.category)
                .map(|c| c.targets.iter().map(|t| t.ext().to_ascii_uppercase()).collect())
                .unwrap_or_default(),
        }
    }

    /// Folder: labels for the category dropdown ("All images", ...).
    pub fn categories(&self) -> Vec<String> {
        match &self.kind {
            Kind::Folder { contents } => {
                contents.iter().map(|c| format!("All {}", category_plural(c.category))).collect()
            }
            Kind::File { .. } => Vec::new(),
        }
    }

    /// Something to do (Start includes it).
    pub fn runnable(&self) -> bool {
        !self.choices().is_empty()
    }

    fn selected(&self) -> Option<Selected> {
        match &self.kind {
            Kind::File { actions, .. } => actions.get(self.choice).map(|a| Selected::File(*a)),
            Kind::Folder { contents } => {
                let c = contents.get(self.category)?;
                c.targets.get(self.choice).map(|t| Selected::Folder(c.category, *t))
            }
        }
    }

    /// Choose `target` if this row offers it (file: converting to it; folder: in the current
    /// category, else the first category that has it). Returns whether it did.
    fn choose(&mut self, target: Format) -> bool {
        match &self.kind {
            Kind::File { actions, .. } => match actions.iter().position(|a| *a == Action::Convert(target)) {
                Some(i) => {
                    self.choice = i;
                    true
                }
                None => false,
            },
            Kind::Folder { contents } => {
                let in_current =
                    contents.get(self.category).and_then(|c| c.targets.iter().position(|t| *t == target));
                if let Some(i) = in_current {
                    self.choice = i;
                    return true;
                }
                for (ci, c) in contents.iter().enumerate() {
                    if let Some(i) = c.targets.iter().position(|t| *t == target) {
                        (self.category, self.choice) = (ci, i);
                        return true;
                    }
                }
                false
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selected {
    File(Action),
    Folder(Category, Format),
}

/// One `enqueue` to send: a few specs that belong in one batch (one notification).
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub jobs: Vec<JobSpec>,
}

pub struct List {
    items: Vec<Item>,
    offer: Offer,
}

impl List {
    pub fn new(offer: Offer) -> Self {
        List { items: Vec::new(), offer }
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Add paths not already listed (same path twice = once); returns how many were added.
    pub fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> usize {
        let mut n = 0;
        for p in paths {
            if self.items.iter().any(|i| i.path == p) {
                continue;
            }
            let kind = if p.is_dir() { self.folder_kind() } else { self.file_kind(&p) };
            self.items.push(Item { path: p, kind, choice: 0, category: 0, recursive: false });
            n += 1;
        }
        n
    }

    pub fn remove(&mut self, i: usize) {
        if i < self.items.len() {
            self.items.remove(i);
        }
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn set_choice(&mut self, i: usize, choice: usize) {
        if let Some(it) = self.items.get_mut(i)
            && choice < it.choices().len()
        {
            it.choice = choice;
        }
    }

    /// Folder: switch category; keeps the same target when the new category has it.
    pub fn set_category(&mut self, i: usize, category: usize) {
        let Some(it) = self.items.get_mut(i) else { return };
        let Kind::Folder { contents } = &it.kind else { return };
        let Some(new) = contents.get(category) else { return };
        let target = contents.get(it.category).and_then(|c| c.targets.get(it.choice)).copied();
        it.choice = target.and_then(|t| new.targets.iter().position(|x| *x == t)).unwrap_or(0);
        it.category = category;
    }

    pub fn set_recursive(&mut self, i: usize, on: bool) {
        if let Some(it) = self.items.get_mut(i)
            && it.is_folder()
        {
            it.recursive = on;
        }
    }

    /// "All to": conversion targets every runnable row offers (file rows: their own list;
    /// folder rows: any of their categories), in the first row's order, like the menus.
    pub fn common_targets(&self) -> Vec<Format> {
        let mut lists = self.items.iter().filter(|i| i.runnable()).map(|i| match &i.kind {
            Kind::File { actions, .. } => actions
                .iter()
                .filter_map(|a| match a {
                    Action::Convert(f) => Some(*f),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            Kind::Folder { contents } => {
                let mut all = Vec::new();
                for t in contents.iter().flat_map(|c| &c.targets) {
                    if !all.contains(t) {
                        all.push(*t);
                    }
                }
                all
            }
        });
        let Some(first) = lists.next() else { return Vec::new() };
        let rest: Vec<Vec<Format>> = lists.collect();
        if rest.is_empty() {
            return Vec::new(); // one row: its own dropdown is enough
        }
        first.into_iter().filter(|t| rest.iter().all(|l| l.contains(t))).collect()
    }

    /// Set every row that can to `target`.
    pub fn set_all(&mut self, target: Format) {
        for it in &mut self.items {
            it.choose(target);
        }
    }

    /// The requests Start sends: one per conversion target for files, one per extraction
    /// mode, one per folder (a refused folder must not hold up the files). Unrunnable rows
    /// are left out. Order follows the list.
    pub fn requests(&self) -> Vec<Request> {
        let mut out: Vec<(Option<Selected>, Request)> = Vec::new();
        for it in &self.items {
            let Some(sel) = it.selected() else { continue };
            let input = WirePath(it.path.clone());
            match sel {
                Selected::File(a) => {
                    if let Some((_, r)) = out.iter_mut().find(|(s, _)| *s == Some(sel)) {
                        r.jobs[0].inputs.push(input);
                        continue;
                    }
                    out.push((Some(sel), Request { jobs: vec![file_spec(a, input)] }));
                }
                Selected::Folder(category, target) => {
                    let mut options = serde_json::Map::new();
                    options.insert("contents".into(), contents_name(category).into());
                    options.insert("recursive".into(), it.recursive.into());
                    let spec = JobSpec {
                        op: Op::Convert,
                        inputs: vec![input],
                        target: Some(target.ext().to_owned()),
                        options,
                        tool: None,
                        params: None,
                    };
                    out.push((None, Request { jobs: vec![spec] }));
                }
            }
        }
        out.into_iter().map(|(_, r)| r).collect()
    }

    fn file_kind(&self, p: &Path) -> Kind {
        let format = spindle_helper::ext_format(p);
        let mut actions = Vec::new();
        if let Some(f) = format {
            // Animated GIF/WebP can't be told from the name: offer the video targets too,
            // like the menus (a still image then fails in the worker with a clear reason).
            let mut targets = (self.offer)(Detected { format: f, animated: false });
            if matches!(f, Format::Gif | Format::WebP) {
                for t in (self.offer)(Detected { format: f, animated: true }) {
                    if !targets.contains(&t) {
                        targets.push(t);
                    }
                }
            }
            actions.extend(targets.into_iter().map(Action::Convert));
            if can_extract(f) {
                actions.extend([Action::ExtractHere, Action::ExtractFolder]);
            }
        }
        Kind::File { format, actions }
    }

    /// Per category, every target some file of it can go to (same as `targets --dump`
    /// `contents`), in matrix order.
    fn folder_kind(&self) -> Kind {
        let mut contents = Vec::new();
        for category in [Category::Image, Category::Video, Category::Audio] {
            let mut targets: Vec<Format> = Vec::new();
            for f in Format::ALL.iter().filter(|f| f.category() == category) {
                for t in (self.offer)(Detected { format: *f, animated: false }) {
                    if !targets.contains(&t) {
                        targets.push(t);
                    }
                }
            }
            targets.sort_by_key(|t| Format::ALL.iter().position(|x| x == t));
            if !targets.is_empty() {
                contents.push(Contents { category, targets });
            }
        }
        Kind::Folder { contents }
    }
}

fn file_spec(a: Action, input: WirePath) -> JobSpec {
    let mut options = serde_json::Map::new();
    let (op, target) = match a {
        Action::Convert(f) => (Op::Convert, Some(f.ext().to_owned())),
        Action::ExtractHere => {
            options.insert("mode".into(), "smart".into());
            (Op::Extract, None)
        }
        Action::ExtractFolder => {
            options.insert("mode".into(), "folder".into());
            (Op::Extract, None)
        }
    };
    JobSpec { op, inputs: vec![input], target, options, tool: None, params: None }
}

fn contents_name(c: Category) -> &'static str {
    match c {
        Category::Image => "image",
        Category::Video => "video",
        _ => "audio",
    }
}

fn category_noun(c: Category) -> &'static str {
    match c {
        Category::Image => "image",
        Category::Audio => "audio",
        Category::Video => "video",
        Category::Document => "document",
        Category::Archive => "archive",
    }
}

fn category_plural(c: Category) -> &'static str {
    match c {
        Category::Image => "images",
        Category::Audio => "audio",
        Category::Video => "videos",
        Category::Document => "documents",
        Category::Archive => "archives",
    }
}

/// Mark a folder request the user confirmed (more than `MAX_FOLDER_FILES` files).
pub fn confirm_many(jobs: &mut [JobSpec]) {
    for j in jobs {
        j.options.insert("many_files".into(), true.into());
    }
}

/// The same extraction, with the password the user typed.
pub fn with_password(mut spec: JobSpec, password: &str) -> JobSpec {
    spec.options.insert("password".into(), password.into());
    spec
}

#[cfg(test)]
mod tests {
    use super::*;
    use spindle_core::Capabilities;

    /// Every matrix pair, as if every engine were built.
    fn all(d: Detected) -> Vec<Format> {
        spindle_core::convert_targets(d, Capabilities { office: false })
    }

    fn list_with(paths: &[&Path]) -> List {
        let mut l = List::new(all);
        l.add(paths.iter().map(|p| p.to_path_buf()));
        l
    }

    #[test]
    fn rows_by_name() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("Photos");
        std::fs::create_dir(&dir).unwrap();
        let l = list_with(&[
            Path::new("/x/a.png"),
            Path::new("/x/b.tar.gz"),
            Path::new("/x/c.unknownext"),
            &dir,
            Path::new("/x/a.png"),
        ]);
        assert_eq!(l.len(), 4, "duplicate dropped");
        let [png, tgz, unk, folder] = l.items() else { panic!() };
        assert_eq!(png.kind_label(), "PNG image");
        assert!(png.choices().contains(&"JPG".to_owned()) && !png.choices().contains(&"PNG".to_owned()));
        assert!(!png.choices().contains(&"MP4".to_owned()), "a still PNG has no video targets");
        assert_eq!(tgz.choices(), ["Extract here", "Extract to folder"]);
        assert!(!unk.runnable());
        assert_eq!(unk.kind_label(), "Unsupported file type");
        assert!(folder.is_folder());
        assert_eq!(folder.categories(), ["All images", "All videos", "All audio"]);
        assert!(folder.choices().contains(&"WEBP".to_owned()));

        let l = list_with(&[Path::new("/x/a.gif")]);
        assert!(l.items()[0].choices().contains(&"MP4".to_owned()), "a GIF may be animated");
    }

    #[test]
    fn common_targets_like_the_menus() {
        let l = list_with(&[Path::new("/x/a.png")]);
        assert!(l.common_targets().is_empty(), "one row: no 'all to'");
        let l = list_with(&[Path::new("/x/a.png"), Path::new("/x/b.jpg")]);
        let c = l.common_targets();
        assert!(c.contains(&Format::WebP) && !c.contains(&Format::Png) && !c.contains(&Format::Jpeg));
        let l = list_with(&[Path::new("/x/a.png"), Path::new("/x/b.mp3")]);
        assert!(l.common_targets().is_empty(), "image + audio share nothing");
        let l = list_with(&[Path::new("/x/a.mp4"), Path::new("/x/b.mp3"), Path::new("/x/c.unknownext")]);
        assert!(l.common_targets().contains(&Format::Wav), "video + audio -> audio targets");
    }

    #[test]
    fn set_all_and_requests() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("Music");
        std::fs::create_dir(&dir).unwrap();
        let mut l = list_with(&[
            Path::new("/x/a.png"),
            Path::new("/x/b.jpg"),
            Path::new("/x/c.zip"),
            Path::new("/x/d.zip"),
            Path::new("/x/e.mp3"),
            &dir,
            Path::new("/x/f.nope"),
        ]);
        l.set_all(Format::WebP); // images + folder (switches to its image category)
        l.set_choice(3, 1); // d.zip: extract to folder
        let wav = l.items()[4].choices().iter().position(|c| c == "WAV").unwrap();
        l.set_choice(4, wav);
        l.set_recursive(5, true);
        let r = l.requests();
        assert_eq!(r.len(), 5, "{r:#?}");
        // Both images in one request (one batch, one notification).
        assert_eq!(r[0].jobs.len(), 1);
        assert_eq!(r[0].jobs[0].target.as_deref(), Some("webp"));
        assert_eq!(r[0].jobs[0].inputs.len(), 2);
        assert_eq!((r[1].jobs[0].op, r[1].jobs[0].options["mode"].as_str()), (Op::Extract, Some("smart")));
        assert_eq!(r[2].jobs[0].options["mode"], "folder");
        assert_eq!(r[3].jobs[0].target.as_deref(), Some("wav"));
        let f = &r[4].jobs[0];
        assert_eq!((f.target.as_deref(), f.inputs[0].0.as_path()), (Some("webp"), dir.as_path()));
        assert_eq!(f.options["contents"], "image");
        assert_eq!(f.options["recursive"], true);
    }

    #[test]
    fn folder_category_keeps_target_when_it_can() {
        let t = tempfile::tempdir().unwrap();
        let mut l = list_with(&[t.path()]);
        let mp3 = |l: &List| l.items()[0].choices().iter().position(|c| c == "MP3");
        l.set_category(0, 1); // videos
        let i = mp3(&l).unwrap();
        l.set_choice(0, i);
        l.set_category(0, 2); // audio: MP3 there too
        assert_eq!(l.items()[0].choices()[l.items()[0].choice], "MP3");
        l.set_category(0, 0); // images: no MP3 -> first
        assert_eq!(l.items()[0].choice, 0);
    }

    #[test]
    fn confirm_and_password_options() {
        let mut jobs = vec![file_spec(Action::ExtractHere, WirePath(PathBuf::from("/x/a.zip")))];
        confirm_many(&mut jobs);
        assert_eq!(jobs[0].options["many_files"], true);
        let s = with_password(jobs.remove(0), "hunter2");
        assert_eq!(s.options["password"], "hunter2");
        assert_eq!(s.options["mode"], "smart");
    }
}
