//! Markdown / TXT -> PDF with Typst (as a library, no CLI). The document is turned into
//! Typst markup in which every piece of the user's text is a string literal (`#"..."`), so
//! nothing in a document can run as Typst code (`#import`, `#read`, `#eval` render as text).
//! The `World` gives Typst only: the generated source, bundled + system fonts, and the local
//! images the Markdown references inside its own folder. No packages, no network, no clock.
//!
//! Fonts (user 2026-12-15): Noto Sans, Noto Sans Devanagari and Noto Sans Mono are bundled
//! (OFL, `fonts/OFL.txt`) so output looks the same on every machine; system fonts are added
//! only when the text has characters those lack (emoji, CJK, ...), as fallback.

use crate::markdown::{parser_options, read_text};
use crate::{EngineError, Input, Options, Outcome, Output, Progress, io_code};
use pulldown_cmark::{BlockQuoteKind, CodeBlockKind, Event, Parser, Tag, TagEnd};
use spindle_core::{ErrorCode, Format};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use typst::diag::{FileError, FileResult};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook, FontInfo};
use typst::utils::LazyHash;
use typst::{Library, LibraryExt, World};

/// Bundled fonts: (file, bytes).
const FONTS: &[&[u8]] = &[
    include_bytes!("../fonts/NotoSans-Regular.ttf"),
    include_bytes!("../fonts/NotoSans-Bold.ttf"),
    include_bytes!("../fonts/NotoSans-Italic.ttf"),
    include_bytes!("../fonts/NotoSans-BoldItalic.ttf"),
    include_bytes!("../fonts/NotoSansDevanagari-Regular.ttf"),
    include_bytes!("../fonts/NotoSansDevanagari-Bold.ttf"),
    include_bytes!("../fonts/NotoSansMono-Regular.ttf"),
    include_bytes!("../fonts/NotoSansMono-Bold.ttf"),
];

/// Images a document may embed: at most this many bytes each, this many pixels.
const MAX_IMAGE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 100_000_000;
/// TXT: a run without spaces longer than this gets break opportunities (zero-width spaces).
const LONG_RUN: usize = 100;

fn io_err(e: io::Error) -> EngineError {
    EngineError::new(io_code(&e), e.to_string())
}

fn bundled() -> &'static [(Font, FontInfo)] {
    static FONTS_LOADED: OnceLock<Vec<(Font, FontInfo)>> = OnceLock::new();
    FONTS_LOADED.get_or_init(|| {
        FONTS
            .iter()
            .flat_map(|data| Font::iter(Bytes::new(*data)))
            .map(|f| {
                let info = f.info().clone();
                (f, info)
            })
            .collect()
    })
}

/// A font for the store: bundled (in memory) or a system file loaded on first use.
enum Slot {
    Ready(Font),
    Path(PathBuf, u32, OnceLock<Option<Font>>),
}

impl Slot {
    fn get(&self) -> Option<Font> {
        match self {
            Slot::Ready(f) => Some(f.clone()),
            Slot::Path(p, i, cell) => {
                cell.get_or_init(|| Font::new(Bytes::new(std::fs::read(p).ok()?), *i)).clone()
            }
        }
    }
}

struct DocWorld {
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    fonts: Vec<Slot>,
    main: Source,
    files: HashMap<FileId, Bytes>,
}

impl DocWorld {
    fn new(markup: String, files: HashMap<FileId, Bytes>, text: &str) -> Self {
        let mut infos = Vec::new();
        let mut fonts = Vec::new();
        for (font, info) in bundled() {
            infos.push(info.clone());
            fonts.push(Slot::Ready(font.clone()));
        }
        if needs_system_fonts(text) {
            for (path, info) in typst_kit::fonts::system() {
                infos.push(info);
                fonts.push(Slot::Path(path.path, path.index, OnceLock::new()));
            }
        }
        let main = Source::new(file_id("/main.typ"), markup);
        DocWorld {
            library: LazyHash::new(Library::builder().build()),
            book: LazyHash::new(FontBook::from_infos(infos)),
            fonts,
            main,
            files,
        }
    }
}

/// Characters the bundled fonts don't have (emoji, CJK, Arabic...): then scan system fonts,
/// which costs a few hundred ms, so only then.
fn needs_system_fonts(text: &str) -> bool {
    let fonts = bundled();
    text.chars()
        .filter(|c| !c.is_whitespace() && !c.is_control() && *c != '\u{200B}' && *c != '\u{FEFF}')
        .any(|c| !fonts.iter().any(|(_, info)| info.coverage.contains(c as u32)))
}

fn file_id(path: &str) -> FileId {
    RootedPath::new(VirtualRoot::Project, VirtualPath::new(path).expect("valid virtual path")).intern()
}

impl World for DocWorld {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }
    fn book(&self) -> &LazyHash<FontBook> {
        &self.book
    }
    fn main(&self) -> FileId {
        self.main.id()
    }
    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main.id() { Ok(self.main.clone()) } else { Err(FileError::AccessDenied) }
    }
    fn file(&self, id: FileId) -> FileResult<Bytes> {
        self.files.get(&id).cloned().ok_or(FileError::AccessDenied)
    }
    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.get(index)?.get()
    }
    fn today(&self, _offset: Option<Duration>) -> Option<Datetime> {
        None
    }
}

/// Markdown -> PDF. `options.base_dir`: the Markdown file's folder (local images are read
/// from there and below, never above); `options.title`: the file's name.
pub fn markdown_to_pdf(
    input: Box<dyn Input>,
    options: &Options,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    let source = read_text(input)?;
    progress.percent(10.0);
    let base = options.get("base_dir").and_then(|v| v.as_str()).map(PathBuf::from);
    let fallback = options.get("title").and_then(|v| v.as_str()).unwrap_or("Document");
    let mut doc = Converter::new(base.as_deref());
    let body = doc.convert(&source);
    let title = doc.title.clone().unwrap_or_else(|| fallback.to_owned());
    let markup = format!("{}{}", preamble(&title, false), body);
    typeset(markup, doc.files, &source, output, progress)
}

/// TXT -> PDF: monospace, lines and spacing kept, long lines wrapped.
pub fn text_to_pdf(
    input: Box<dyn Input>,
    options: &Options,
    output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    let source = read_text(input)?;
    progress.percent(10.0);
    let title = options.get("title").and_then(|v| v.as_str()).unwrap_or("Document");
    let text = breakable(&source.replace("\r\n", "\n").replace('\t', "    "));
    let markup = format!("{}#raw(block: true, {});\n", preamble(title, true), string(&text));
    typeset(markup, HashMap::new(), &source, output, progress)
}

fn typeset(
    markup: String,
    files: HashMap<FileId, Bytes>,
    text: &str,
    mut output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    let world = DocWorld::new(markup, files, text);
    progress.percent(30.0);
    let compiled = typst::compile::<typst_layout::PagedDocument>(&world).output;
    let document = compiled.map_err(|diags| {
        let detail: Vec<String> = diags.iter().take(3).map(|d| d.message.to_string()).collect();
        EngineError::new(ErrorCode::CorruptFile, format!("typesetting failed: {}", detail.join("; ")))
    })?;
    progress.percent(80.0);
    let pdf = typst_pdf::pdf(&document, &typst_pdf::PdfOptions::default()).map_err(|diags| {
        let detail: Vec<String> = diags.iter().take(3).map(|d| d.message.to_string()).collect();
        EngineError::new(ErrorCode::CorruptFile, format!("PDF export failed: {}", detail.join("; ")))
    })?;
    output.write_all(&pdf).map_err(io_err)?;
    output.flush().map_err(io_err)?;
    progress.percent(100.0);
    let pages = document.pages().len();
    Ok(Outcome {
        method: format!("typst ({pages} page{})", if pages == 1 { "" } else { "s" }),
        gpu_failed: None,
    })
}

/// Page, fonts and the small helpers the generated body calls.
fn preamble(title: &str, plain_text: bool) -> String {
    let mut p = format!(
        r##"#set document(title: {title})
#set page(paper: "a4", margin: (x: 2cm, y: 2.2cm), numbering: "1")
#set text(font: ("Noto Sans", "Noto Sans Devanagari"), size: 10.5pt)
#set par(justify: false, leading: 0.65em)
#show raw: set text(font: ("Noto Sans Mono", "Noto Sans Devanagari"), size: 9pt)
"##,
        title = string(title)
    );
    if !plain_text {
        p.push_str(
            r##"#show raw.where(block: true): block.with(fill: luma(246), inset: 8pt, radius: 3pt, width: 100%)
#show heading: set block(above: 1.4em, below: 0.8em)
#show link: set text(fill: rgb("#0969da"))
#set table(stroke: 0.5pt + luma(180), inset: 6pt)
#let mdquote(body) = block(inset: (left: 10pt, y: 4pt), stroke: (left: 2pt + luma(190)), text(fill: luma(80), body))
#let mdalert(kind, body) = block(width: 100%, inset: 8pt, fill: luma(246), stroke: (left: 3pt + rgb("#0969da")), [#strong(kind) \ #body])
#let mdcheck(done) = box(width: 0.8em, height: 0.8em, stroke: 0.6pt, baseline: 0.1em, inset: 1.5pt, if done { box(width: 100%, height: 100%, fill: luma(40)) })
"##,
        );
    }
    p
}

/// A Typst string literal: the only way user text enters the markup.
fn string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Zero-width spaces inside runs longer than [`LONG_RUN`] without whitespace, so a 1 MB
/// line still wraps instead of running off the page.
fn breakable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut run = 0;
    for c in text.chars() {
        if c.is_whitespace() {
            run = 0;
        } else {
            run += 1;
            if run > LONG_RUN {
                out.push('\u{200B}');
                run = 1;
            }
        }
        out.push(c);
    }
    out
}

/// Markdown events -> Typst markup.
struct Converter<'a> {
    base: Option<&'a Path>,
    out: Vec<String>,
    files: HashMap<FileId, Bytes>,
    title: Option<String>,
    title_from_h1: bool,
    heading: Option<(u8, String)>,
    code: Option<(Option<String>, String)>,
    image: Option<(String, String)>,
    footnotes: HashMap<String, String>,
    footnote_label: Vec<String>,
}

const FOOTNOTE_OPEN: char = '\u{E000}';
const FOOTNOTE_CLOSE: char = '\u{E001}';

impl<'a> Converter<'a> {
    fn new(base: Option<&'a Path>) -> Self {
        Converter {
            base,
            out: vec![String::new()],
            files: HashMap::new(),
            title: None,
            title_from_h1: false,
            heading: None,
            code: None,
            image: None,
            footnotes: HashMap::new(),
            footnote_label: Vec::new(),
        }
    }

    fn push(&mut self, s: &str) {
        self.out.last_mut().expect("an output buffer").push_str(s);
    }

    fn text(&mut self, t: &str) {
        if let Some((_, s)) = &mut self.heading {
            s.push_str(t);
        }
        if let Some((_, alt)) = &mut self.image {
            alt.push_str(t);
            return;
        }
        if let Some((_, code)) = &mut self.code {
            code.push_str(t);
            return;
        }
        let lit = format!("#{};", string(t));
        self.push(&lit);
    }

    fn convert(&mut self, source: &str) -> String {
        let mut in_metadata = false;
        for event in Parser::new_ext(source, parser_options()) {
            match event {
                Event::Start(Tag::MetadataBlock(_)) => in_metadata = true,
                Event::End(TagEnd::MetadataBlock(_)) => in_metadata = false,
                _ if in_metadata => {}
                Event::Start(tag) => self.start(tag),
                Event::End(tag) => self.end(tag),
                Event::Text(t) => self.text(&t),
                Event::Code(t) => {
                    if let Some((_, s)) = &mut self.heading {
                        s.push_str(&t);
                    }
                    let lit = format!("#raw({});", string(&t));
                    self.push(&lit);
                }
                Event::Html(h) | Event::InlineHtml(h) => {
                    let lower = h.trim().to_ascii_lowercase();
                    if matches!(lower.as_str(), "<br>" | "<br/>" | "<br />") {
                        self.push("#linebreak();");
                    } else {
                        // Raw HTML can't be laid out: shown as written, as text.
                        self.text(&h);
                    }
                }
                Event::SoftBreak => self.text(" "),
                Event::HardBreak => self.push("#linebreak();"),
                Event::Rule => self.push("#line(length: 100%);\n\n"),
                Event::TaskListMarker(done) => {
                    self.push(if done { "#mdcheck(true); " } else { "#mdcheck(false); " })
                }
                Event::FootnoteReference(label) => {
                    let mark = format!("{FOOTNOTE_OPEN}{label}{FOOTNOTE_CLOSE}");
                    self.push(&mark);
                }
                Event::InlineMath(t) | Event::DisplayMath(t) => self.text(&t),
            }
        }
        let body = self.out.pop().unwrap_or_default();
        self.place_footnotes(&body)
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                let n = level as u8;
                self.heading = Some((n, String::new()));
                self.push(&format!("#heading(level: {n})["));
            }
            Tag::BlockQuote(kind) => match kind {
                None => self.push("#mdquote["),
                Some(k) => {
                    let label = match k {
                        BlockQuoteKind::Note => "Note",
                        BlockQuoteKind::Tip => "Tip",
                        BlockQuoteKind::Important => "Important",
                        BlockQuoteKind::Warning => "Warning",
                        BlockQuoteKind::Caution => "Caution",
                    };
                    self.push(&format!("#mdalert({})[", string(label)));
                }
            },
            Tag::CodeBlock(kind) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => {
                        l.split_whitespace().next().map(str::to_owned).filter(|l| !l.is_empty())
                    }
                    CodeBlockKind::Indented => None,
                };
                self.code = Some((lang, String::new()));
            }
            Tag::List(None) => self.push("#list("),
            Tag::List(Some(start)) => self.push(&format!("#enum(start: {start}, ")),
            Tag::Item => self.push("["),
            Tag::Table(aligns) => {
                let align: Vec<&str> = aligns
                    .iter()
                    .map(|a| match a {
                        pulldown_cmark::Alignment::Center => "center",
                        pulldown_cmark::Alignment::Right => "right",
                        _ => "left",
                    })
                    .collect();
                self.push(&format!(
                    "#table(columns: {}, align: ({},), ",
                    aligns.len().max(1),
                    align.join(", ")
                ));
            }
            Tag::TableHead => self.push("table.header("),
            Tag::TableRow => {}
            Tag::TableCell => self.push("["),
            Tag::Emphasis => self.push("#emph["),
            Tag::Strong => self.push("#strong["),
            Tag::Strikethrough => self.push("#strike["),
            Tag::Superscript => self.push("#super["),
            Tag::Subscript => self.push("#sub["),
            Tag::Link { dest_url, .. } => {
                if dest_url.is_empty() {
                    self.push("#[");
                } else {
                    self.push(&format!("#link({})[", string(&dest_url)));
                }
            }
            Tag::Image { dest_url, .. } => self.image = Some((dest_url.to_string(), String::new())),
            Tag::FootnoteDefinition(label) => {
                self.footnote_label.push(label.to_string());
                self.out.push(String::new());
            }
            Tag::HtmlBlock => {}
            Tag::MetadataBlock(_) => {}
            Tag::DefinitionList | Tag::DefinitionListTitle | Tag::DefinitionListDefinition => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.push("\n\n"),
            TagEnd::Heading(_) => {
                if let Some((level, text)) = self.heading.take() {
                    // Title: the first H1, else the first heading of any level.
                    let text = text.trim().to_owned();
                    if !text.is_empty() && !self.title_from_h1 && (self.title.is_none() || level == 1) {
                        self.title = Some(text);
                        self.title_from_h1 = level == 1;
                    }
                }
                self.push("]\n\n");
            }
            TagEnd::BlockQuote(_) => self.push("]\n\n"),
            TagEnd::CodeBlock => {
                if let Some((lang, code)) = self.code.take() {
                    let code = code.strip_suffix('\n').unwrap_or(&code).to_owned();
                    let lang = lang.map(|l| format!("lang: {}, ", string(&l))).unwrap_or_default();
                    self.push(&format!("#raw(block: true, {lang}{});\n\n", string(&code)));
                }
            }
            TagEnd::List(_) => self.push(")\n\n"),
            TagEnd::Item => self.push("],"),
            TagEnd::Table => self.push(")\n\n"),
            TagEnd::TableHead => self.push("),"),
            TagEnd::TableRow => {}
            TagEnd::TableCell => self.push("],"),
            TagEnd::Emphasis
            | TagEnd::Strong
            | TagEnd::Strikethrough
            | TagEnd::Superscript
            | TagEnd::Subscript
            | TagEnd::Link => self.push("]"),
            TagEnd::Image => {
                if let Some((url, alt)) = self.image.take() {
                    let markup = self.image_markup(&url, &alt);
                    self.push(&markup);
                }
            }
            TagEnd::FootnoteDefinition => {
                let body = self.out.pop().unwrap_or_default();
                if let Some(label) = self.footnote_label.pop() {
                    self.footnotes.entry(label).or_insert(body);
                }
            }
            TagEnd::HtmlBlock | TagEnd::MetadataBlock(_) => {}
            TagEnd::DefinitionList | TagEnd::DefinitionListTitle | TagEnd::DefinitionListDefinition => {}
        }
    }

    /// A local image (inside the Markdown's folder, a format Typst reads, within the size
    /// caps) is embedded; anything else becomes its alt text in brackets.
    fn image_markup(&mut self, url: &str, alt: &str) -> String {
        let fallback = || {
            let shown = if alt.trim().is_empty() { url } else { alt };
            format!("#emph[#{};]", string(&format!("[{shown}]")))
        };
        let Some((bytes, format, width_px)) = self.base.and_then(|b| load_image(b, url)) else {
            return fallback();
        };
        let n = self.files.len();
        let id = file_id(&format!("/img/{n}.{}", format.ext()));
        self.files.insert(id, Bytes::new(bytes));
        // 96 dpi; wider than the text column -> fit the column.
        let width = match width_px {
            Some(px) if (px as f64) * 0.75 < 470.0 => format!("{}pt", px as f64 * 0.75),
            _ => "100%".into(),
        };
        format!(
            "#image({}, alt: {}, width: {width});",
            string(&format!("/img/{n}.{}", format.ext())),
            string(alt)
        )
    }

    /// Footnote markers -> `#footnote[...]` with the definition's body (definitions may come
    /// after their use, so markers are placed once the whole document is converted).
    fn place_footnotes(&self, body: &str) -> String {
        let mut out = String::with_capacity(body.len());
        let mut rest = body;
        while let Some(open) = rest.find(FOOTNOTE_OPEN) {
            out.push_str(&rest[..open]);
            let after = &rest[open + FOOTNOTE_OPEN.len_utf8()..];
            let Some(close) = after.find(FOOTNOTE_CLOSE) else {
                rest = after;
                continue;
            };
            let label = &after[..close];
            match self.footnotes.get(label) {
                Some(def) => out.push_str(&format!("#footnote[{}]", def.trim_end())),
                None => out.push_str(&format!("#{};", string(&format!("[^{label}]")))),
            }
            rest = &after[close + FOOTNOTE_CLOSE.len_utf8()..];
        }
        out.push_str(rest);
        out
    }
}

/// Read `url` relative to `base` if it is a local file inside `base`, an image format
/// Typst embeds, and within the caps. Remote URLs are never fetched.
fn load_image(base: &Path, url: &str) -> Option<(Vec<u8>, Format, Option<u32>)> {
    if url.contains("://") || url.starts_with("data:") || url.starts_with('/') || url.starts_with('\\') {
        return None;
    }
    let decoded = percent_decode(url.split(['?', '#']).next()?);
    let root = base.canonicalize().ok()?;
    let path = root.join(&decoded).canonicalize().ok()?;
    if !path.starts_with(&root) {
        return None; // `../` out of the Markdown's folder
    }
    let mut file = std::fs::File::open(&path).ok()?;
    if file.metadata().ok()?.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    (&mut file).take(MAX_IMAGE_BYTES).read_to_end(&mut bytes).ok()?;
    let format = spindle_core::detect(&bytes, path.file_name())?.format;
    if !matches!(format, Format::Png | Format::Jpeg | Format::Gif | Format::Svg | Format::WebP) {
        return None;
    }
    let width = if format == Format::Svg {
        None
    } else {
        let (w, h) = image::ImageReader::new(io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()?
            .into_dimensions()
            .ok()?;
        if u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS {
            return None;
        }
        Some(w)
    };
    Some((bytes, format, width))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(v) = b
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok())
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn markup(md: &str, base: Option<&Path>) -> (String, Converter<'static>) {
        // Leak the base for the 'static converter in tests.
        let base: Option<&'static Path> = base.map(|b| &*Box::leak(b.to_path_buf().into_boxed_path()));
        let mut c = Converter::new(base);
        let m = c.convert(md);
        (m, c)
    }

    fn pdf(md: &str, base: Option<&Path>) -> (Vec<u8>, String) {
        let mut c = {
            let base: Option<&'static Path> = base.map(|b| &*Box::leak(b.to_path_buf().into_boxed_path()));
            Converter::new(base)
        };
        let body = c.convert(md);
        let markup = format!("{}{}", preamble(c.title.as_deref().unwrap_or("t"), false), body);
        let out = std::sync::Arc::new(std::sync::Mutex::new(io::Cursor::new(Vec::new())));
        let outcome =
            typeset(markup, c.files, md, Box::new(SharedCursor(out.clone())), &mut |_p: f32| {}).unwrap();
        let bytes = out.lock().unwrap().get_ref().clone();
        (bytes, outcome.method)
    }

    struct SharedCursor(std::sync::Arc<std::sync::Mutex<io::Cursor<Vec<u8>>>>);
    impl Read for SharedCursor {
        fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
            self.0.lock().unwrap().read(b)
        }
    }
    impl Write for SharedCursor {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl io::Seek for SharedCursor {
        fn seek(&mut self, p: io::SeekFrom) -> io::Result<u64> {
            self.0.lock().unwrap().seek(p)
        }
    }

    #[test]
    fn user_text_is_never_code() {
        let md = "# Title #import \"x\"\n\nText with #read(\"/etc/passwd\") and #eval(\"1+1\") and $x$ and @label and <tag> and \\ backslash \"quotes\".\n";
        let (m, c) = markup(md, None);
        assert!(
            m.contains(r##"#"Text with #read(\"/etc/passwd\") and #eval(\"1+1\") and $x$ and @label and "##),
            "{m}"
        );
        assert_eq!(c.title.as_deref(), Some("Title #import \"x\""));
        // And it compiles: the text shows up as text, no file is read.
        let (bytes, method) = pdf(md, None);
        assert!(bytes.starts_with(b"%PDF-"));
        assert_eq!(method, "typst (1 page)");
    }

    #[test]
    fn gfm_constructs_compile() {
        let md = "---\nfront: matter\n---\n# हिंदी नोट\n\n## Table\n\n| a | b |\n|:--|--:|\n| 1 | **2** |\n\n- [x] done\n- [ ] todo\n  1. nested\n\n> [!WARNING]\n> careful\n\n> plain quote\n\nText[^n] ~~gone~~ `code` <br> next.\n\n```rust\nfn main() {}\n```\n\n---\n\n[^n]: The note.\n";
        let (m, _) = markup(md, None);
        assert!(!m.contains("front"), "front matter dropped");
        assert!(m.contains("#footnote[") && m.contains("#mdalert(\"Warning\")"));
        let (bytes, method) = pdf(md, None);
        assert!(bytes.starts_with(b"%PDF-"), "{method}");
    }

    #[test]
    fn local_images_inside_the_folder_only() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("doc");
        std::fs::create_dir(&sub).unwrap();
        let png = {
            let mut v = Vec::new();
            image::RgbImage::from_pixel(40, 20, image::Rgb([200, 30, 30]))
                .write_to(&mut io::Cursor::new(&mut v), image::ImageFormat::Png)
                .unwrap();
            v
        };
        std::fs::write(sub.join("pic one.png"), &png).unwrap();
        std::fs::write(dir.path().join("outside.png"), &png).unwrap();
        let md = "![inside](pic%20one.png) ![escape](../outside.png) ![remote](https://example.invalid/x.png) ![abs](/etc/x.png)";
        let (m, c) = markup(md, Some(&sub));
        assert_eq!(m.matches("#image(").count(), 1, "{m}");
        assert!(m.contains("[escape]") && m.contains("[remote]") && m.contains("[abs]"));
        assert_eq!(c.files.len(), 1);
        let (bytes, _) = pdf(md, Some(&sub));
        assert!(bytes.starts_with(b"%PDF-"));
    }

    #[test]
    fn emoji_and_cjk_fall_back_to_system_fonts() {
        // Machines without such fonts (CI containers) show boxes; nothing to check there.
        let has = |c: char| typst_kit::fonts::system().any(|(_, info)| info.coverage.contains(c as u32));
        let (emoji, cjk) = (has('😀'), has('中'));
        let (bytes, _) = pdf("# Hi\n\nemoji 😀 and 中文\n", None);
        let pdf = String::from_utf8_lossy(&bytes);
        let system_fonts = pdf
            .split("/BaseFont")
            .skip(1)
            .filter(|s| {
                !s.trim_start().trim_start_matches('/').split('/').next().unwrap_or("").contains("Noto")
            })
            .count();
        // Colour emoji are drawn as Type 3 fonts (no /BaseFont).
        if emoji {
            assert!(pdf.contains("/Type3") || system_fonts > 0, "emoji not drawn with a system font");
        }
        if cjk {
            assert!(system_fonts > 0, "CJK not drawn with a system font");
        }
    }

    #[test]
    fn long_runs_get_break_opportunities() {
        let s = breakable(&"x".repeat(250));
        assert_eq!(s.matches('\u{200B}').count(), 2);
        assert_eq!(breakable("short words stay"), "short words stay");
    }

    #[test]
    fn system_fonts_only_when_needed() {
        assert!(!needs_system_fonts("Plain English, Café, नमस्ते, Ελληνικά, Кириллица 123"));
        assert!(needs_system_fonts("emoji 😀"));
        assert!(needs_system_fonts("中文"));
    }
}
