//! Asana rich text (`html_notes` / `html_text`) → Markdown.
//!
//! Sibling of the ADF walker ([`super::adf`]): a total, defensive converter
//! from a tracker's rich-text format into the Markdown subset
//! [`crate::markdown::write_markdown_to_fragment`] understands. Asana rich
//! text is **guaranteed-valid XML** wrapped in a `<body>` root (per the API
//! docs), so this walks `quick-xml` events rather than tag-souping.
//!
//! Supported tags (the documented task/story set): `strong em u s code pre ol
//! ul li a blockquote h1 h2 hr img`. Unknown tags — Asana adds new ones over
//! time — are ignored with their inner text kept, the API docs' own "reading
//! defensively" guidance. Plain text passes through unescaped-but-unmodified;
//! stray Markdown metacharacters in Asana prose render as Markdown after
//! import (the same tolerance the Trello/Linear converters have for their
//! already-Markdown sources).
//!
//! Asana specifics:
//! - `<u>` (underline) has no Markdown/TipTap-import analog → the styling is
//!   dropped, the text kept (cosmetic).
//! - `<a data-asana-type="user">` (@-mentions) degrade to their text content:
//!   the converter can't know whether the person will resolve in the import's
//!   user-mapping ladder, and an `href` to their Asana "My Tasks" is noise.
//!   All other `<a>` tags keep text + href.
//! - `<img data-asana-gid="G">` references an *attachment* by gid (inline
//!   images are attachments in Asana). The caller passes the task's own
//!   attachment map (`gid → rewritten Wodo route`); unmatched or
//!   `data-asana-deleted` images are dropped (alt text kept) and counted.

use std::collections::HashMap;

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

/// Result of one conversion: the Markdown plus the count of inline images
/// that could not be resolved against the attachment map (deleted, or owned
/// by another object) and were dropped.
pub struct HtmlConversion {
    pub markdown: String,
    pub dropped_images: usize,
}

/// One entry on the open-list stack: `None` = bullet list, `Some(n)` = the
/// next ordinal of a numbered list.
type ListEntry = Option<u32>;

struct Walker<'a> {
    out: String,
    /// Inner text of the `<a>` currently being captured (plus its target).
    link: Option<LinkCapture>,
    list_stack: Vec<ListEntry>,
    in_blockquote: bool,
    in_pre: bool,
    image_urls: &'a HashMap<String, String>,
    dropped_images: usize,
}

struct LinkCapture {
    text: String,
    href: Option<String>,
    is_user_mention: bool,
}

/// Convert one Asana rich-text payload to Markdown. `image_urls` maps the
/// owning object's attachment gids to their rewritten Wodo routes.
///
/// Total: malformed input (which the API promises not to send) degrades to
/// whatever was converted up to the parse error plus the remaining raw text
/// stripped of tags — never a panic, never an `Err`.
pub fn html_to_markdown(html: &str, image_urls: &HashMap<String, String>) -> HtmlConversion {
    let mut w = Walker {
        out: String::with_capacity(html.len()),
        link: None,
        list_stack: Vec::new(),
        in_blockquote: false,
        in_pre: false,
        image_urls,
        dropped_images: 0,
    };

    let mut reader = Reader::from_str(html);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => w.start(&e),
            Ok(Event::Empty(e)) => {
                // Self-closed form of a container (e.g. `<a data-asana-gid="1"/>`)
                // or a void tag (`<hr/>`, `<img/>`).
                w.start(&e);
                w.end(e.name().as_ref());
            }
            Ok(Event::End(e)) => w.end(e.name().as_ref()),
            Ok(Event::Text(t)) => {
                // quick-xml 0.41 emits entity refs as their own GeneralRef
                // events, so Text is literal — no unescaping needed here.
                let text = t.decode().map(|c| c.into_owned()).unwrap_or_default();
                w.text(&text);
            }
            Ok(Event::GeneralRef(e)) => {
                // Resolve `&amp;` / `&#38;` (separate events in 0.41) back to the
                // referenced character and emit it as text.
                if let Ok(name) = e.decode() {
                    if let Ok(ch) = quick_xml::escape::unescape(&format!("&{name};")) {
                        w.text(&ch);
                    }
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}      // comments/PIs/CDATA — Asana never sends them
            Err(_) => break, // defensive: emit what we have
        }
    }

    // Collapse the block-boundary padding into clean paragraph breaks.
    let markdown = normalize_blank_lines(&w.out);
    HtmlConversion {
        markdown,
        dropped_images: w.dropped_images,
    }
}

impl Walker<'_> {
    /// Where inline content goes: the link capture when inside `<a>`.
    fn sink(&mut self) -> &mut String {
        match &mut self.link {
            Some(l) => &mut l.text,
            None => &mut self.out,
        }
    }

    fn push(&mut self, s: &str) {
        self.sink().push_str(s);
    }

    fn ensure_line_start(&mut self) {
        if !self.out.is_empty() && !self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }

    fn ensure_blank_line(&mut self) {
        if self.out.is_empty() {
            return;
        }
        while !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
    }

    fn start(&mut self, e: &BytesStart) {
        match e.name().as_ref() {
            b"body" => {}
            b"strong" if !self.in_pre => self.push("**"),
            b"em" if !self.in_pre => self.push("*"),
            b"s" if !self.in_pre => self.push("~~"),
            b"code" if !self.in_pre => self.push("`"),
            b"u" => {} // underline: styling dropped, text kept
            b"h1" => {
                self.ensure_blank_line();
                self.out.push_str("# ");
            }
            b"h2" => {
                self.ensure_blank_line();
                self.out.push_str("## ");
            }
            b"hr" => {
                self.ensure_blank_line();
                self.out.push_str("---");
                self.ensure_blank_line();
            }
            b"blockquote" => {
                self.ensure_blank_line();
                self.out.push_str("> ");
                self.in_blockquote = true;
            }
            b"pre" => {
                self.ensure_blank_line();
                self.out.push_str("```\n");
                self.in_pre = true;
            }
            b"ol" => {
                if self.list_stack.is_empty() {
                    self.ensure_blank_line();
                }
                self.list_stack.push(Some(1));
            }
            b"ul" => {
                if self.list_stack.is_empty() {
                    self.ensure_blank_line();
                }
                self.list_stack.push(None);
            }
            b"li" => {
                self.ensure_line_start();
                let depth = self.list_stack.len().saturating_sub(1);
                let indent = "  ".repeat(depth);
                match self.list_stack.last_mut() {
                    Some(Some(n)) => {
                        let marker = format!("{indent}{n}. ");
                        *n += 1;
                        self.out.push_str(&marker);
                    }
                    _ => self.out.push_str(&format!("{indent}- ")),
                }
            }
            b"a" => {
                let href = attr(e, b"href");
                let is_user_mention = attr(e, b"data-asana-type").as_deref() == Some("user");
                self.link = Some(LinkCapture {
                    text: String::new(),
                    href,
                    is_user_mention,
                });
            }
            b"img" => self.image(e),
            _ => {} // unknown tag: keep inner content, ignore the tag
        }
    }

    fn end(&mut self, name: &[u8]) {
        match name {
            b"strong" if !self.in_pre => self.push("**"),
            b"em" if !self.in_pre => self.push("*"),
            b"s" if !self.in_pre => self.push("~~"),
            b"code" if !self.in_pre => self.push("`"),
            b"h1" | b"h2" => self.ensure_blank_line(),
            b"blockquote" => {
                self.in_blockquote = false;
                self.ensure_blank_line();
            }
            b"pre" => {
                self.in_pre = false;
                self.ensure_line_start();
                self.out.push_str("```");
                self.ensure_blank_line();
            }
            b"ol" | b"ul" => {
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.ensure_blank_line();
                }
            }
            b"a" => {
                if let Some(l) = self.link.take() {
                    let text = if l.text.is_empty() {
                        l.href.clone().unwrap_or_default()
                    } else {
                        l.text
                    };
                    match l.href {
                        // Mentions degrade to text; a "My Tasks" href is noise.
                        _ if l.is_user_mention => self.out.push_str(&text),
                        Some(href) if !href.is_empty() => {
                            self.out.push_str(&format!("[{text}]({href})"));
                        }
                        _ => self.out.push_str(&text),
                    }
                }
            }
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.in_pre {
            self.out.push_str(text);
        } else if self.in_blockquote && self.link.is_none() {
            // Blockquotes hold no nested blocks (Asana's own nesting rule),
            // so continuing the quote across newlines is a simple prefix.
            self.push(&text.replace('\n', "\n> "));
        } else {
            self.push(text);
        }
    }

    fn image(&mut self, e: &BytesStart) {
        let alt = attr(e, b"alt").unwrap_or_default();
        let deleted = attr(e, b"data-asana-deleted").as_deref() == Some("true");
        let resolved = attr(e, b"data-asana-gid")
            .filter(|_| !deleted)
            .and_then(|gid| self.image_urls.get(&gid).cloned());
        match resolved {
            Some(url) => {
                // Images are blocks in Asana; give the embed its own paragraph
                // so `write_markdown_to_fragment` emits a block-level image.
                self.ensure_blank_line();
                self.out.push_str(&format!("![{alt}]({url})"));
                self.ensure_blank_line();
            }
            None => {
                // Deleted or foreign attachment: keep the alt text (the docs'
                // own fallback guidance), count the loss.
                self.dropped_images += 1;
                if !alt.is_empty() {
                    self.push(&alt);
                }
            }
        }
    }
}

/// Read one attribute's unescaped value.
fn attr(e: &BytesStart, name: &[u8]) -> Option<String> {
    e.attributes().flatten().find_map(|a| {
        if a.key.as_ref() != name {
            return None;
        }
        let raw = String::from_utf8_lossy(&a.value);
        Some(
            quick_xml::escape::unescape(&raw)
                .map(|v| v.into_owned())
                .unwrap_or_else(|_| raw.into_owned()),
        )
    })
}

/// Trim the output and collapse 3+ consecutive newlines to a paragraph break.
fn normalize_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut newlines = 0usize;
    for ch in s.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push(ch);
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md(html: &str) -> String {
        html_to_markdown(html, &HashMap::new()).markdown
    }

    #[test]
    fn inline_marks() {
        assert_eq!(
            md("<body>a <strong>b</strong> <em>c</em> <s>d</s> <code>e</code> <u>f</u></body>"),
            "a **b** *c* ~~d~~ `e` f"
        );
    }

    #[test]
    fn headers_rule_and_paragraphs() {
        assert_eq!(
            md("<body><h1>Title</h1>Intro text\n\nSecond para<h2>Sub</h2><hr/>End</body>"),
            "# Title\n\nIntro text\n\nSecond para\n\n## Sub\n\n---\n\nEnd"
        );
    }

    #[test]
    fn lists_ordered_unordered_and_nested() {
        assert_eq!(
            md("<body><ul><li>one</li><li>two<ul><li>deep</li></ul></li></ul></body>"),
            "- one\n- two\n  - deep"
        );
        assert_eq!(
            md("<body><ol><li>first</li><li>second</li></ol></body>"),
            "1. first\n2. second"
        );
    }

    #[test]
    fn blockquote_and_pre() {
        assert_eq!(
            md("<body><blockquote>wise\nwords</blockquote></body>"),
            "> wise\n> words"
        );
        assert_eq!(
            md("<body><pre>let x = 1;\nlet y = 2;</pre></body>"),
            "```\nlet x = 1;\nlet y = 2;\n```"
        );
        // Marks inside pre stay literal (no ** injection into code).
        assert_eq!(
            md("<body><pre>a <strong>b</strong></pre></body>"),
            "```\na b\n```"
        );
    }

    #[test]
    fn links_and_mentions() {
        assert_eq!(
            md("<body>see <a href=\"https://example.com\">docs</a></body>"),
            "see [docs](https://example.com)"
        );
        // User mention → plain text, the "My Tasks" href is dropped.
        assert_eq!(
            md(
                "<body><a data-asana-gid=\"54321\" data-asana-type=\"user\" \
                href=\"https://app.asana.com/0/56789/list\">@Tim</a> ping</body>"
            ),
            "@Tim ping"
        );
        // Task link keeps text + href.
        assert_eq!(
            md("<body><a data-asana-gid=\"1234\" data-asana-type=\"task\" \
                href=\"https://app.asana.com/0/5678/1234\">Buy milk</a></body>"),
            "[Buy milk](https://app.asana.com/0/5678/1234)"
        );
        // Empty inner text falls back to the href.
        assert_eq!(
            md("<body><a href=\"https://x.dev\"/></body>"),
            "[https://x.dev](https://x.dev)"
        );
        // Marks inside link text survive.
        assert_eq!(
            md("<body><a href=\"https://x.dev\"><strong>bold</strong> link</a></body>"),
            "[**bold** link](https://x.dev)"
        );
    }

    #[test]
    fn inline_images_resolve_by_gid() {
        let mut map = HashMap::new();
        map.insert(
            "111".to_string(),
            "/api/spaces/s1/attachments/a1".to_string(),
        );
        let conv = html_to_markdown(
            "<body>Look:<img data-asana-gid=\"111\" alt=\"shot\"/>done</body>",
            &map,
        );
        assert_eq!(
            conv.markdown,
            "Look:\n\n![shot](/api/spaces/s1/attachments/a1)\n\ndone"
        );
        assert_eq!(conv.dropped_images, 0);
    }

    #[test]
    fn foreign_and_deleted_images_drop_with_count() {
        let mut map = HashMap::new();
        map.insert("111".to_string(), "/x".to_string());
        let conv = html_to_markdown(
            "<body><img data-asana-gid=\"999\" alt=\"gone\"/><img data-asana-gid=\"111\" data-asana-deleted=\"true\"/></body>",
            &map,
        );
        assert_eq!(conv.markdown, "gone");
        assert_eq!(conv.dropped_images, 2);
    }

    #[test]
    fn unknown_tags_keep_content() {
        assert_eq!(
            md("<body><object data-asana-type=\"milestones\">M1, M2</object> tail</body>"),
            "M1, M2 tail"
        );
    }

    #[test]
    fn entities_unescape() {
        assert_eq!(md("<body>a &amp; b &lt;c&gt;</body>"), "a & b <c>");
    }

    #[test]
    fn empty_and_whitespace() {
        assert_eq!(md("<body></body>"), "");
        assert_eq!(md(""), "");
    }
}
