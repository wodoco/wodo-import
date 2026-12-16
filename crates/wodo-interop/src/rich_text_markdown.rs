//! Rich text (a TipTap `XmlFragment`) as markdown plus tags, for MCP reads
//! and writes (WDO-237). This module reads; `write` is its inverse.
//!
//! What markdown has is written as markdown: paragraphs, headings, bullet,
//! numbered and task lists (nested lists indented under their item),
//! blockquotes, code blocks, GFM tables, horizontal rules, hard breaks (a
//! trailing `\`; in a table cell, which is one line, `<br>`, and `<br><br>`
//! between paragraphs), and the bold, italic, strike, code and link marks. Every
//! other node is a self-closing tag named after the editor node, at its
//! position, with all its attributes: `<itemEmbed itemId="…"/>`,
//! `<image src="…" alt="…" width=75/>`, `<wodoWidget config="…"/>`. String
//! values are quoted; booleans and numbers aren't, so they keep their type
//! through a write. One format for every custom node, so an agent can copy
//! what it read without per-node rules.
//!
//! Escaping, so that what an agent copies back writes the same content:
//! - text writes `&` as `&amp;` and `<` as `&lt;`, inside code too, so a
//!   `<tag` in the output is always a node; nobody can forge one by typing it
//! - text backslash-escapes what markdown would read as syntax: `\` `` ` ``
//!   `*` `_` `[` `]` `~` anywhere, and `#` `>` `-` `+` `=` or a number with
//!   `.` or `)` at a line start
//! - code is wrapped in a backtick fence longer than any run of backticks in
//!   it, instead of escaped
//! - attribute values also escape `"` and `>`; link targets and a code
//!   block's language escape like text
//!
//! Marks markdown lacks (underline, highlight, …) are left out; the
//! server's write guard refuses a write that would drop them.

pub mod write;

pub use write::{
    append_fragment, decode_entities, parse_markdown, replace_fragment, write_nodes, ItemResolver,
    Node,
};

use yrs::branch::{Branch, BranchPtr};
use yrs::types::text::YChange;
use yrs::{
    Any, Map, MapRef, Out, ReadTxn, Text, XmlElementRef, XmlFragment, XmlFragmentRef, XmlOut,
};

/// Deeper nesting is left out (the editor makes nothing near this deep)
const MAX_DEPTH: usize = 64;

/// The fragment as markdown plus tags; empty blocks are left out
pub fn fragment_to_markdown<T: ReadTxn>(txn: &T, frag: &XmlFragmentRef) -> String {
    blocks(txn, frag.children(txn), 0).join("\n\n")
}

/// The blocks among `children`, rendered
fn blocks<T: ReadTxn>(
    txn: &T,
    children: impl Iterator<Item = XmlOut>,
    depth: usize,
) -> Vec<String> {
    if depth > MAX_DEPTH {
        return Vec::new();
    }
    children
        .filter_map(|child| block(txn, child, depth))
        .filter(|rendered| !rendered.trim().is_empty())
        .collect()
}

fn block<T: ReadTxn>(txn: &T, node: XmlOut, depth: usize) -> Option<String> {
    let elem = match node {
        XmlOut::Element(elem) => elem,
        XmlOut::Text(text) => return Some(escape_line_starts(&inline_text(txn, &text))),
        XmlOut::Fragment(frag) => {
            return Some(blocks(txn, frag.children(txn), depth + 1).join("\n\n"))
        }
    };
    let rendered = match elem.tag().as_ref() {
        "paragraph" => inline(txn, &elem, HARD_BREAK),
        "heading" => {
            let level = attr_number(txn, &elem, "level")
                .unwrap_or(1.0)
                .clamp(1.0, 6.0) as usize;
            let mut text = inline(txn, &elem, HARD_BREAK);
            // Trailing `#`s after a space would read as the heading's
            // closing sequence
            let start = text.trim_end_matches('#').len();
            if start < text.len() && text[..start].ends_with(' ') {
                text.insert(start, '\\');
            }
            format!("{} {}", "#".repeat(level), text)
        }
        "bulletList" => list(txn, &elem, ListKind::Bullet, depth),
        "orderedList" => {
            let start = attr_number(txn, &elem, "start").unwrap_or(1.0).max(0.0) as u64;
            list(txn, &elem, ListKind::Ordered(start), depth)
        }
        "taskList" => list(txn, &elem, ListKind::Task, depth),
        "blockquote" => blocks(txn, elem.children(txn), depth + 1)
            .join("\n\n")
            .lines()
            .map(|line| match line {
                "" => ">".to_string(),
                line => format!("> {line}"),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        "codeBlock" => {
            // Escaped, on the fence's line
            let language =
                escape_entities(&attr_string(txn, &elem, "language").unwrap_or_default())
                    .replace(['\n', '\r'], " ");
            let code: String = elem
                .children(txn)
                .filter_map(|child| match child {
                    XmlOut::Text(text) => Some(escape_entities(&plain(txn, &text))),
                    _ => None,
                })
                .collect();
            let fence = "`".repeat((longest_backtick_run(&code) + 1).max(3));
            format!("{fence}{language}\n{code}\n{fence}")
        }
        "horizontalRule" => "---".to_string(),
        "table" => table(txn, &elem, depth),
        _ => {
            // A custom node; a container's content follows its tag
            let mut parts = vec![tag(txn, &elem)];
            parts.extend(blocks(txn, elem.children(txn), depth + 1));
            parts.join("\n\n")
        }
    };
    Some(rendered)
}

#[derive(Clone, Copy)]
enum ListKind {
    Bullet,
    Ordered(u64),
    Task,
}

/// One line per item, its marker first; an item's further blocks (a nested
/// list, another paragraph) indented to its text
fn list<T: ReadTxn>(txn: &T, elem: &XmlElementRef, kind: ListKind, depth: usize) -> String {
    let mut lines = Vec::new();
    let items = elem.children(txn).filter_map(|child| match child {
        XmlOut::Element(item) => Some(item),
        _ => None,
    });
    for (i, item) in items.enumerate() {
        let marker = match kind {
            ListKind::Bullet => "- ".to_string(),
            // The start comes from the document: no overflow
            ListKind::Ordered(start) => format!("{}. ", start.saturating_add(i as u64)),
            ListKind::Task => match attr_bool(txn, &item, "checked") {
                true => "- [x] ".to_string(),
                false => "- [ ] ".to_string(),
            },
        };
        // Nested content lines up with the text after a bullet's "- "
        let indent = match kind {
            ListKind::Ordered(_) => " ".repeat(marker.len()),
            ListKind::Bullet | ListKind::Task => "  ".to_string(),
        };
        let parts = blocks(txn, item.children(txn), depth + 1);
        let mut content = String::new();
        for (j, part) in parts.iter().enumerate() {
            if j > 0 {
                // A nested list follows its line; another block is a new
                // paragraph of the item
                content.push_str(if is_list(part) { "\n" } else { "\n\n" });
            }
            content.push_str(part);
        }
        let mut item_lines = content.lines();
        lines.push(format!("{marker}{}", item_lines.next().unwrap_or("")));
        for line in item_lines {
            lines.push(match line {
                "" => String::new(),
                line => format!("{indent}{line}"),
            });
        }
    }
    lines.join("\n")
}

/// Whether a rendered block is a list (a paragraph starting like one is
/// escaped)
fn is_list(rendered: &str) -> bool {
    let first = rendered.lines().next().unwrap_or("");
    first.starts_with("- ")
        || first
            .split_once(". ")
            .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// GFM: the first row is the header row
fn table<T: ReadTxn>(txn: &T, elem: &XmlElementRef, depth: usize) -> String {
    let rows: Vec<Vec<String>> = elem
        .children(txn)
        .filter_map(|row| match row {
            XmlOut::Element(row) => Some(
                row.children(txn)
                    .filter_map(|cell| match cell {
                        XmlOut::Element(cell) => Some(cell_line(txn, &cell, depth + 1)),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        })
        .collect();
    let Some(header) = rows.first() else {
        return String::new();
    };
    let line = |cells: &[String]| format!("| {} |", cells.join(" | "));
    let mut out = vec![line(header), line(&vec!["---".to_string(); header.len()])];
    out.extend(rows[1..].iter().map(|row| line(row)));
    out.join("\n")
}

/// A cell's content on its one line: a hard break is `<br>` and paragraphs
/// are separated by `<br><br>`, the forms the writer reads back in a cell.
/// Other blocks share the line as they are.
fn cell_line<T: ReadTxn>(txn: &T, cell: &XmlElementRef, depth: usize) -> String {
    if depth > MAX_DEPTH {
        return String::new();
    }
    cell.children(txn)
        .filter_map(|child| match child {
            XmlOut::Element(p) if p.tag().as_ref() == "paragraph" => {
                Some(inline(txn, &p, CELL_HARD_BREAK))
            }
            other => block(txn, other, depth),
        })
        .filter(|rendered| !rendered.trim().is_empty())
        .collect::<Vec<_>>()
        .join(CELL_PARAGRAPH_BREAK)
        .replace('|', "\\|")
        .replace('\n', " ")
}

/// A hard break: a trailing `\`
const HARD_BREAK: &str = "\\\n";

/// A hard break and a paragraph break in a table cell, which is one line
const CELL_HARD_BREAK: &str = "<br>";
const CELL_PARAGRAPH_BREAK: &str = "<br><br>";

/// The inline content of a paragraph or heading: text with marks, hard
/// breaks as `hard_break`, and inline nodes as tags. Spaces at its edges are
/// left out: markdown has none (four leading ones would even make a code
/// block).
fn inline<T: ReadTxn>(txn: &T, elem: &XmlElementRef, hard_break: &str) -> String {
    let mut out = String::new();
    for child in elem.children(txn) {
        match child {
            XmlOut::Text(text) => out.push_str(&inline_text(txn, &text)),
            XmlOut::Element(inner) if inner.tag().as_ref() == "hardBreak" => {
                out.push_str(hard_break)
            }
            XmlOut::Element(inner) => out.push_str(&tag(txn, &inner)),
            XmlOut::Fragment(_) => {}
        }
    }
    escape_line_starts(out.trim_matches([' ', '\t']))
}

/// A mark markdown has, with what tells two of a kind apart (a link's href).
/// Code isn't one: each code run is its own span (`code_span`).
#[derive(Clone, PartialEq)]
enum Mark {
    Link(String),
    Bold,
    Italic,
    Strike,
}

impl Mark {
    fn open(&self) -> &'static str {
        match self {
            Mark::Link(_) => "[",
            Mark::Bold => "**",
            Mark::Italic => "*",
            Mark::Strike => "~~",
        }
    }

    fn close(&self) -> String {
        match self {
            Mark::Link(href) => format!(
                "]({})",
                escape_entities(href)
                    .replace(' ', "%20")
                    .replace(')', "%29")
            ),
            other => other.open().to_string(),
        }
    }
}

/// Text runs with their marks. Marks open and close as runs change, kept
/// nested: closing one closes those opened after it, which reopen if the
/// next run still has them. Whitespace at a run's edges stays outside its
/// delimiters (markdown doesn't read `**bold **` as bold).
fn inline_text<T: ReadTxn>(txn: &T, text: &yrs::XmlTextRef) -> String {
    let mut out = String::new();
    let mut open: Vec<Mark> = Vec::new();
    // Whitespace that ended the last run: after its closing delimiters
    let mut pending = String::new();
    for run in text.diff(txn, YChange::identity) {
        let Out::Any(Any::String(chunk)) = run.insert else {
            continue;
        };
        let (marks, code) = run_marks(run.attributes.as_deref());
        let (lead, core, trail) = match code {
            // Code keeps its spaces
            true => ("", chunk.as_ref(), ""),
            false => {
                let core = chunk.trim();
                if core.is_empty() {
                    pending.push_str(&chunk);
                    continue;
                }
                let start = chunk.len() - chunk.trim_start().len();
                (&chunk[..start], core, &chunk[start + core.len()..])
            }
        };
        // Keep the open marks the run has, up to the first it lacks
        let keep = open.iter().take_while(|m| marks.contains(m)).count();
        while open.len() > keep {
            let mark = open.pop().expect("an open mark");
            out.push_str(&mark.close());
        }
        out.push_str(&std::mem::take(&mut pending));
        out.push_str(lead);
        for mark in marks {
            if !open.contains(&mark) {
                out.push_str(mark.open());
                open.push(mark);
            }
        }
        match code {
            true => out.push_str(&code_span(core)),
            false => out.push_str(&escape_markdown(core)),
        }
        pending.push_str(trail);
    }
    while let Some(mark) = open.pop() {
        out.push_str(&mark.close());
    }
    out.push_str(&pending);
    out
}

/// A run's marks markdown has, outermost first (a link around the rest), and
/// whether it is code
fn run_marks(attrs: Option<&yrs::types::Attrs>) -> (Vec<Mark>, bool) {
    let Some(attrs) = attrs else {
        return (Vec::new(), false);
    };
    let has = |name: &str| {
        attrs
            .get(name)
            .is_some_and(|v| !matches!(v, Any::Null | Any::Bool(false)))
    };
    let mut marks = Vec::new();
    if let Some(Any::Map(link)) = attrs.get("link") {
        if let Some(Any::String(href)) = link.get("href") {
            marks.push(Mark::Link(href.to_string()));
        }
    }
    for (name, mark) in [
        ("bold", Mark::Bold),
        ("italic", Mark::Italic),
        ("strike", Mark::Strike),
    ] {
        if has(name) {
            marks.push(mark);
        }
    }
    (marks, has("code"))
}

/// Inline code in a fence of backticks longer than any run in it; padded
/// with a space when it starts or ends with a backtick or space (markdown
/// strips one from each side)
fn code_span(code: &str) -> String {
    let code = escape_entities(code);
    let fence = "`".repeat(longest_backtick_run(&code) + 1);
    let edge = |c: Option<char>| matches!(c, Some('`' | ' '));
    let pad = if edge(code.chars().next()) || edge(code.chars().last()) {
        " "
    } else {
        ""
    };
    format!("{fence}{pad}{code}{pad}{fence}")
}

fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

fn plain<T: ReadTxn>(txn: &T, text: &yrs::XmlTextRef) -> String {
    text.diff(txn, YChange::identity)
        .into_iter()
        .filter_map(|run| match run.insert {
            Out::Any(Any::String(chunk)) => Some(chunk.to_string()),
            _ => None,
        })
        .collect()
}

/// `<tag a="…" b=75/>`, attributes by name: strings quoted, booleans and
/// numbers bare
fn tag<T: ReadTxn>(txn: &T, elem: &XmlElementRef) -> String {
    let mut attrs: Vec<(String, String)> = attr_map(elem)
        .iter(txn)
        .filter_map(|(name, value)| {
            let Out::Any(value) = value else {
                return None;
            };
            let rendered = match value {
                Any::Null | Any::Undefined => return None,
                Any::Bool(b) => b.to_string(),
                Any::Number(n) => number(n),
                Any::BigInt(n) => n.to_string(),
                Any::String(s) => format!("\"{}\"", escape_attr(&s)),
                other => format!("\"{}\"", escape_attr(&other.to_string())),
            };
            Some((name.to_string(), rendered))
        })
        .collect();
    attrs.sort();
    let mut out = format!("<{}", elem.tag());
    for (name, value) in attrs {
        out.push_str(&format!(" {name}={value}"));
    }
    out.push_str("/>");
    out
}

/// A number as JavaScript writes it: 75, not 75.0
fn number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        (n as i64).to_string()
    } else {
        n.to_string()
    }
}

/// The element's attributes with their values' types
pub(crate) fn attr_map(elem: &XmlElementRef) -> MapRef {
    let branch: &Branch = elem.as_ref();
    MapRef::from(BranchPtr::from(branch))
}

fn attr_value<T: ReadTxn>(txn: &T, elem: &XmlElementRef, name: &str) -> Option<Any> {
    match attr_map(elem).get(txn, name)? {
        Out::Any(value) => Some(value),
        _ => None,
    }
}

fn attr_string<T: ReadTxn>(txn: &T, elem: &XmlElementRef, name: &str) -> Option<String> {
    match attr_value(txn, elem, name)? {
        Any::String(s) => Some(s.to_string()),
        Any::Null | Any::Undefined => None,
        other => Some(other.to_string()),
    }
}

/// A number, whether stored as one or as text (older writers stored "2")
fn attr_number<T: ReadTxn>(txn: &T, elem: &XmlElementRef, name: &str) -> Option<f64> {
    match attr_value(txn, elem, name)? {
        Any::Number(n) => Some(n),
        Any::BigInt(n) => Some(n as f64),
        Any::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// A boolean, whether stored as one or as text (older writers stored "true")
fn attr_bool<T: ReadTxn>(txn: &T, elem: &XmlElementRef, name: &str) -> bool {
    match attr_value(txn, elem, name) {
        Some(Any::Bool(b)) => b,
        Some(Any::String(s)) => s.as_ref() == "true",
        _ => false,
    }
}

/// `&` and `<` as entities: what code and attribute values need
fn escape_entities(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;")
}

/// Text outside code: markdown syntax backslash-escaped, then entities
fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '`' | '*' | '_' | '[' | ']' | '~') {
            out.push('\\');
        }
        out.push(c);
    }
    escape_entities(&out)
}

/// Escapes what a line would start a block with: `#` `>` `-` `+` `=`, or a
/// number followed by `.` or `)`
fn escape_line_starts(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let indent = line.len() - line.trim_start_matches(' ').len();
            let (spaces, rest) = line.split_at(indent);
            if rest.starts_with(['#', '>', '-', '+', '=']) {
                return format!("{spaces}\\{rest}");
            }
            let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
            if digits > 0 && rest[digits..].starts_with(['.', ')']) {
                return format!("{spaces}{}\\{}", &rest[..digits], &rest[digits..]);
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Also `"` and `>`, so a tag ends at its own `/>`
fn escape_attr(value: &str) -> String {
    escape_entities(value)
        .replace('"', "&quot;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::types::Attrs;
    use yrs::{Doc, Transact, TransactionMut, Xml, XmlElementPrelim, XmlTextPrelim};

    /// A paragraph of text runs, each with its marks
    fn paragraph(txn: &mut TransactionMut, parent: &impl XmlFragment, runs: &[(&str, Attrs)]) {
        let p: XmlElementRef =
            parent.insert(txn, parent.len(txn), XmlElementPrelim::empty("paragraph"));
        let text = p.insert(txn, 0, XmlTextPrelim::new(""));
        for (chunk, attrs) in runs {
            let at = text.len(txn);
            text.insert_with_attributes(txn, at, chunk, attrs.clone());
        }
    }

    fn plain_paragraph(txn: &mut TransactionMut, parent: &impl XmlFragment, text: &str) {
        paragraph(txn, parent, &[(text, Attrs::new())]);
    }

    fn marks(names: &[&str]) -> Attrs {
        names
            .iter()
            .map(|n| ((*n).into(), Any::Bool(true)))
            .collect()
    }

    fn element(
        txn: &mut TransactionMut,
        parent: &impl XmlFragment,
        tag: &str,
        attrs: &[(&str, &str)],
    ) -> XmlElementRef {
        let e: XmlElementRef = parent.insert(txn, parent.len(txn), XmlElementPrelim::empty(tag));
        for (name, value) in attrs {
            e.insert_attribute(txn, *name, *value);
        }
        e
    }

    fn render(build: impl FnOnce(&mut TransactionMut, &XmlFragmentRef)) -> String {
        let doc = Doc::new();
        let frag = doc.get_or_insert_xml_fragment("content");
        build(&mut doc.transact_mut(), &frag);
        let txn = doc.transact();
        fragment_to_markdown(&txn, &frag)
    }

    #[test]
    fn blocks_are_markdown_separated_by_blank_lines() {
        let out = render(|txn, frag| {
            let h = element(txn, frag, "heading", &[("level", "2")]);
            h.insert(txn, 0, XmlTextPrelim::new("Plan"));
            plain_paragraph(txn, frag, "Intro");
            let quote = element(txn, frag, "blockquote", &[]);
            plain_paragraph(txn, &quote, "Quoted");
            plain_paragraph(txn, &quote, "Again");
            let code = element(txn, frag, "codeBlock", &[("language", "rust")]);
            code.insert(txn, 0, XmlTextPrelim::new("let a = 1;\nlet b = 2;"));
            element(txn, frag, "horizontalRule", &[]);
            // Empty paragraphs are left out
            plain_paragraph(txn, frag, "");
        });
        assert_eq!(
            out,
            "## Plan\n\nIntro\n\n> Quoted\n>\n> Again\n\n```rust\nlet a = 1;\nlet b = 2;\n```\n\n---"
        );
    }

    #[test]
    fn lists_nest_under_their_item() {
        let out = render(|txn, frag| {
            let ol = element(txn, frag, "orderedList", &[("start", "5")]);
            let first = element(txn, &ol, "listItem", &[]);
            plain_paragraph(txn, &first, "Five");
            let ul = element(txn, &first, "bulletList", &[]);
            let nested = element(txn, &ul, "listItem", &[]);
            plain_paragraph(txn, &nested, "Bullet");
            let second = element(txn, &ol, "listItem", &[]);
            plain_paragraph(txn, &second, "Six");
            plain_paragraph(txn, &second, "More about six");
            let tasks = element(txn, frag, "taskList", &[]);
            let done = element(txn, &tasks, "taskItem", &[("checked", "true")]);
            plain_paragraph(txn, &done, "Done");
            let open = element(txn, &tasks, "taskItem", &[("checked", "false")]);
            plain_paragraph(txn, &open, "Open");
        });
        assert_eq!(
            out,
            "5. Five\n   - Bullet\n6. Six\n\n   More about six\n\n- [x] Done\n- [ ] Open"
        );
    }

    #[test]
    fn numbering_counts_items_and_cannot_overflow() {
        let out = render(|txn, frag| {
            let ol = element(
                txn,
                frag,
                "orderedList",
                &[("start", &u64::MAX.to_string())],
            );
            let first = element(txn, &ol, "listItem", &[]);
            plain_paragraph(txn, &first, "Last");
            // Not an item: no number
            ol.insert(txn, ol.len(txn), XmlTextPrelim::new(""));
            let second = element(txn, &ol, "listItem", &[]);
            plain_paragraph(txn, &second, "Still last");
        });
        let max = u64::MAX;
        assert_eq!(out, format!("{max}. Last\n{max}. Still last"));
    }

    #[test]
    fn link_targets_and_languages_escape_like_text() {
        let out = render(|txn, frag| {
            let mut attrs = Attrs::new();
            let mut link = std::collections::HashMap::new();
            link.insert(
                "href".to_string(),
                Any::String("https://x.dev/?a=1&b=<c>".into()),
            );
            attrs.insert("link".into(), Any::Map(std::sync::Arc::new(link)));
            paragraph(txn, frag, &[("site", attrs)]);
            let code = element(txn, frag, "codeBlock", &[("language", "<itemEmbed\nx")]);
            code.insert(txn, 0, XmlTextPrelim::new("code"));
        });
        assert_eq!(
            out,
            "[site](https://x.dev/?a=1&amp;b=&lt;c>)\n\n```&lt;itemEmbed x\ncode\n```"
        );
    }

    #[test]
    fn marks_nest_and_close_in_order() {
        let link = |href: &str| {
            let mut map = std::collections::HashMap::new();
            map.insert("href".to_string(), Any::String(href.into()));
            Any::Map(std::sync::Arc::new(map))
        };
        let out = render(|txn, frag| {
            let mut linked = marks(&["bold"]);
            linked.insert("link".into(), link("https://wodo.dev/a b"));
            paragraph(
                txn,
                frag,
                &[
                    ("plain ", Attrs::new()),
                    ("bold ", marks(&["bold"])),
                    ("both", marks(&["bold", "italic"])),
                    (" ", Attrs::new()),
                    ("site", linked),
                    (" ", Attrs::new()),
                    ("x", marks(&["code"])),
                    (" ", Attrs::new()),
                    ("gone", marks(&["strike"])),
                    // Markdown has no underline: the text stays
                    (" under", marks(&["underline"])),
                ],
            );
        });
        assert_eq!(
            out,
            "plain **bold *both* [site](https://wodo.dev/a%20b)** `x` ~~gone~~ under"
        );
    }

    #[test]
    fn custom_nodes_are_tags_at_their_position() {
        let out = render(|txn, frag| {
            let p = element(txn, frag, "paragraph", &[]);
            p.insert(txn, 0, XmlTextPrelim::new("See "));
            let embed: XmlElementRef = p.insert(txn, 1, XmlElementPrelim::empty("itemEmbed"));
            embed.insert_attribute(txn, "itemId", "5fa7");
            p.insert(txn, 2, XmlTextPrelim::new(" and"));
            let _: XmlElementRef = p.insert(txn, 3, XmlElementPrelim::empty("hardBreak"));
            p.insert(txn, 4, XmlTextPrelim::new("next line"));
            element(
                txn,
                frag,
                "image",
                &[("src", "/api/spaces/s/attachments/a"), ("alt", "chart")],
            );
        });
        assert_eq!(
            out,
            "See <itemEmbed itemId=\"5fa7\"/> and\\\nnext line\n\n<image alt=\"chart\" src=\"/api/spaces/s/attachments/a\"/>"
        );
    }

    #[test]
    fn text_and_attributes_are_escaped() {
        let out = render(|txn, frag| {
            plain_paragraph(txn, frag, "Type <itemEmbed itemId=\"x\"/> & see");
            let code = element(txn, frag, "codeBlock", &[]);
            code.insert(txn, 0, XmlTextPrelim::new("Vec<T> && 'a'"));
            let p = element(txn, frag, "paragraph", &[]);
            let widget: XmlElementRef = p.insert(txn, 0, XmlElementPrelim::empty("wodoWidget"));
            widget.insert_attribute(txn, "config", r#"{"title":"A & <B>"}"#);
        });
        assert_eq!(
            out,
            "Type &lt;itemEmbed itemId=\"x\"/> &amp; see\n\n```\nVec&lt;T> &amp;&amp; 'a'\n```\n\n<wodoWidget config=\"{&quot;title&quot;:&quot;A &amp; &lt;B&gt;&quot;}\"/>"
        );
    }

    #[test]
    fn tables_are_gfm() {
        let out = render(|txn, frag| {
            let table = element(txn, frag, "table", &[]);
            let header = element(txn, &table, "tableRow", &[]);
            for name in ["Name", "Note"] {
                let cell = element(txn, &header, "tableHeader", &[]);
                plain_paragraph(txn, &cell, name);
            }
            let row = element(txn, &table, "tableRow", &[]);
            for value in ["A", "x | y"] {
                let cell = element(txn, &row, "tableCell", &[]);
                plain_paragraph(txn, &cell, value);
            }
        });
        assert_eq!(out, "| Name | Note |\n| --- | --- |\n| A | x \\| y |");
    }

    #[test]
    fn a_cells_breaks_and_paragraphs_stay_on_its_line() {
        let out = render(|txn, frag| {
            let table = element(txn, frag, "table", &[]);
            let header = element(txn, &table, "tableRow", &[]);
            for name in ["Step", "Notes"] {
                let cell = element(txn, &header, "tableHeader", &[]);
                plain_paragraph(txn, &cell, name);
            }
            let row = element(txn, &table, "tableRow", &[]);
            let broken = element(txn, &row, "tableCell", &[]);
            let p = element(txn, &broken, "paragraph", &[]);
            p.insert(txn, 0, XmlTextPrelim::new("First line"));
            let _: XmlElementRef = p.insert(txn, 1, XmlElementPrelim::empty("hardBreak"));
            p.insert(txn, 2, XmlTextPrelim::new("- second"));
            let paragraphs = element(txn, &row, "tableCell", &[]);
            plain_paragraph(txn, &paragraphs, "One");
            plain_paragraph(txn, &paragraphs, "");
            plain_paragraph(txn, &paragraphs, "Two");
        });
        assert_eq!(
            out,
            "| Step | Notes |\n| --- | --- |\n| First line<br>- second | One<br><br>Two |"
        );
    }
}
