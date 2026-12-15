//! Markdown -> one standalone HTML page (`pulldown-cmark`, GitHub-flavoured: tables, task
//! lists, strikethrough, footnotes, alerts). Raw HTML in the source is kept, but the page
//! carries a Content-Security-Policy that blocks every script, frame, plugin, form target and
//! external stylesheet, so a downloaded `.md` can't run code when its HTML is opened.
//! `<meta>` (refresh/redirect) and `<base>`, which CSP doesn't cover, are shown as text.

use crate::text::{self, DecodeReader};
use crate::{EngineError, Input, Options, Outcome, Output, Progress, io_code};
use pulldown_cmark::{Event, HeadingLevel, Options as Md, Parser, Tag, TagEnd};
use spindle_core::ErrorCode;
use std::io::{self, Read, Write};

/// Markdown is text people write: anything bigger is not a document.
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The page's policy: images and media may load (as the author wrote them, also remote);
/// nothing can run, frame, submit, or change the base URL.
pub const CSP: &str = "default-src 'none'; img-src * data:; media-src * data:; style-src 'unsafe-inline'; \
                       form-action 'none'; base-uri 'none'; frame-ancestors 'none'";

const STYLE: &str = r#"
:root { color-scheme: light dark; --fg: #1f2328; --bg: #ffffff; --muted: #59636e; --line: #d1d9e0; --code: #f6f8fa; --link: #0969da; }
@media (prefers-color-scheme: dark) { :root { --fg: #e6edf3; --bg: #0d1117; --muted: #9198a1; --line: #3d444d; --code: #151b23; --link: #4493f8; } }
html { background: var(--bg); color: var(--fg); }
body { margin: 0; font: 16px/1.6 system-ui, -apple-system, "Segoe UI", "Noto Sans", "Noto Sans Devanagari", sans-serif; }
main { max-width: 46rem; margin: 0 auto; padding: 2rem 1.25rem 4rem; overflow-wrap: break-word; }
a { color: var(--link); }
h1, h2 { border-bottom: 1px solid var(--line); padding-bottom: .3em; }
h1, h2, h3, h4, h5, h6 { line-height: 1.25; margin: 1.5em 0 .6em; }
code, pre { font-family: ui-monospace, "Cascadia Mono", "Noto Sans Mono", Consolas, monospace; font-size: .9em; background: var(--code); border-radius: 6px; }
code { padding: .15em .35em; }
pre { padding: 1em; overflow-x: auto; line-height: 1.45; }
pre code { padding: 0; background: none; }
blockquote { margin: 0; padding: 0 1em; color: var(--muted); border-left: .25em solid var(--line); }
table { border-collapse: collapse; display: block; overflow-x: auto; }
th, td { border: 1px solid var(--line); padding: .4em .8em; }
th { background: var(--code); }
img { max-width: 100%; }
hr { border: 0; border-top: 1px solid var(--line); margin: 2em 0; }
li.task { list-style: none; }
.footnote-definition { font-size: .9em; color: var(--muted); }
.markdown-alert { padding: .5em 1em; border-left: .25em solid var(--link); background: var(--code); }
"#;

fn io_err(e: io::Error) -> EngineError {
    EngineError::new(io_code(&e), e.to_string())
}

/// Read a text document whole, decoded to UTF-8 (encodings as [`text::sniff`]).
pub fn read_text(mut input: Box<dyn Input>) -> Result<String, EngineError> {
    let mut head = Vec::with_capacity(text::SNIFF_LEN);
    (&mut input).take(text::SNIFF_LEN as u64).read_to_end(&mut head).map_err(io_err)?;
    input.rewind().map_err(io_err)?;
    let encoding = text::sniff(&head);
    let mut s = String::new();
    let mut limited = DecodeReader::new(input, encoding).take(MAX_BYTES * 3 + 1);
    limited.read_to_string(&mut s).map_err(io_err)?;
    if s.len() as u64 > MAX_BYTES * 3 {
        return Err(EngineError::new(ErrorCode::SafetyRefused, "text document over 64 MB"));
    }
    Ok(s)
}

/// The parser options for every Markdown job (HTML and PDF read it the same way).
pub fn parser_options() -> Md {
    Md::ENABLE_TABLES
        | Md::ENABLE_FOOTNOTES
        | Md::ENABLE_STRIKETHROUGH
        | Md::ENABLE_TASKLISTS
        | Md::ENABLE_GFM
        | Md::ENABLE_YAML_STYLE_METADATA_BLOCKS
}

/// Markdown -> HTML page. Title: the first top-level heading, else the first heading, else
/// `options.title` (the file's name).
pub fn to_html(
    input: Box<dyn Input>,
    options: &Options,
    mut output: Box<dyn Output>,
    progress: &mut dyn Progress,
) -> Result<Outcome, EngineError> {
    let source = read_text(input)?;
    let page = render(&source, options.get("title").and_then(|v| v.as_str()).unwrap_or("Document"));
    output.write_all(page.as_bytes()).map_err(io_err)?;
    output.flush().map_err(io_err)?;
    progress.percent(100.0);
    Ok(Outcome { method: "pulldown-cmark".into(), gpu_failed: None })
}

/// The whole page for `source`.
pub fn render(source: &str, fallback_title: &str) -> String {
    let mut in_metadata = false;
    let events: Vec<Event> = Parser::new_ext(source, parser_options())
        .filter(|e| match e {
            // YAML front matter is data about the file, not part of the page.
            Event::Start(Tag::MetadataBlock(_)) => {
                in_metadata = true;
                false
            }
            Event::End(TagEnd::MetadataBlock(_)) => {
                in_metadata = false;
                false
            }
            _ => !in_metadata,
        })
        .map(|e| match e {
            Event::Html(s) => Event::Html(defuse(&s).into()),
            Event::InlineHtml(s) => Event::InlineHtml(defuse(&s).into()),
            other => other,
        })
        .collect();
    let title = title(&events).unwrap_or_else(|| fallback_title.to_owned());
    let mut body = String::with_capacity(source.len() * 3 / 2);
    pulldown_cmark::html::push_html(&mut body, events.into_iter());
    format!(
        "<!DOCTYPE html>\n<html>\n<head>\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{CSP}\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"generator\" content=\"Spindle\">\n\
         <title>{}</title>\n<style>{STYLE}</style>\n</head>\n<body>\n<main>\n{body}</main>\n</body>\n</html>\n",
        escape(&title)
    )
}

/// Plain text of the first H1, else of the first heading.
fn title(events: &[Event]) -> Option<String> {
    let mut first: Option<String> = None;
    let mut current: Option<(HeadingLevel, String)> = None;
    for e in events {
        match e {
            Event::Start(Tag::Heading { level, .. }) => current = Some((*level, String::new())),
            Event::Text(t) | Event::Code(t) => {
                if let Some((_, s)) = &mut current {
                    s.push_str(t);
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, s)) = current.take() {
                    let s = s.trim().to_owned();
                    if s.is_empty() {
                        continue;
                    }
                    if level == HeadingLevel::H1 {
                        return Some(s);
                    }
                    first.get_or_insert(s);
                }
            }
            _ => {}
        }
    }
    first
}

/// Raw HTML `<meta` and `<base` tags become text: a meta refresh would navigate the page
/// away and `<base>` would re-point every relative link, and CSP stops neither.
fn defuse(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    for (i, _) in lower.match_indices('<') {
        let rest = &lower[i + 1..];
        let tag = |t: &str| {
            rest.strip_prefix(t).is_some_and(|after| {
                after.starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
            })
        };
        if tag("meta") || tag("base") {
            out.push_str(&html[last..i]);
            out.push_str("&lt;");
            last = i + 1;
        }
    }
    out.push_str(&html[last..]);
    out
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gfm_page() {
        let md = "---\ntitle: hidden\n---\n# हिंदी नोट 😀\n\n| a | b |\n|---|---|\n| 1 | ~~2~~ |\n\n- [x] done\n- [ ] todo\n\nText[^1].\n\n[^1]: Note.\n\n![pic](images/pic.png)\n";
        let page = render(md, "file");
        assert!(page.starts_with("<!DOCTYPE html>"));
        assert!(page.contains("<title>हिंदी नोट 😀</title>"), "{page}");
        assert!(page.contains("<table>") && page.contains("<del>2</del>"));
        assert!(page.contains("type=\"checkbox\"") && page.contains("checked"));
        assert!(page.contains("footnote-definition"));
        assert!(page.contains("<img src=\"images/pic.png\" alt=\"pic\""));
        assert!(!page.contains("hidden"), "front matter must not show");
    }

    #[test]
    fn title_falls_back() {
        assert!(render("## Second level\n\ntext", "file").contains("<title>Second level</title>"));
        assert!(render("no heading <x>", "a & b").contains("<title>a &amp; b</title>"));
        assert!(render("## sub\n\n# Main `code`\n", "f").contains("<title>Main code</title>"));
    }

    #[test]
    fn scripts_cannot_run() {
        let md = "<script>alert(1)</script>\n\n<img src=x onerror=\"alert(2)\">\n\n<meta http-equiv=\"refresh\" content=\"0;url=https://evil.example\">\n\n<BASE href=\"https://evil.example/\">\n\n<metadata>ok</metadata>\n";
        let page = render(md, "f");
        // The policy is in the head, before any content, and forbids scripts.
        let csp = page.find("Content-Security-Policy").unwrap();
        assert!(csp < page.find("<main>").unwrap());
        assert!(CSP.starts_with("default-src 'none'") && !CSP.contains("script-src"));
        // meta refresh / base are shown as text; other raw HTML is kept as written.
        assert!(page.contains("&lt;meta http-equiv=\"refresh\"") && page.contains("&lt;BASE href"));
        assert!(page.contains("<metadata>ok</metadata>"));
        assert_eq!(page.matches("<meta ").count(), 4, "only our own: charset, CSP, viewport, generator");
    }

    #[test]
    fn windows_1252_markdown() {
        let page = to_page(b"# Caf\xE9\n\nNa\xEFve.\n");
        assert!(page.contains("<title>Café</title>") && page.contains("Naïve."));
    }

    fn to_page(bytes: &[u8]) -> String {
        let out = std::sync::Arc::new(std::sync::Mutex::new(std::io::Cursor::new(Vec::new())));
        struct Shared(std::sync::Arc<std::sync::Mutex<std::io::Cursor<Vec<u8>>>>);
        impl Read for Shared {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                self.0.lock().unwrap().read(b)
            }
        }
        impl Write for Shared {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().write(b)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        impl std::io::Seek for Shared {
            fn seek(&mut self, p: std::io::SeekFrom) -> io::Result<u64> {
                self.0.lock().unwrap().seek(p)
            }
        }
        to_html(
            Box::new(std::io::Cursor::new(bytes.to_vec())),
            &Options::new(),
            Box::new(Shared(out.clone())),
            &mut |_p: f32| {},
        )
        .unwrap();
        String::from_utf8(out.lock().unwrap().get_ref().clone()).unwrap()
    }
}
