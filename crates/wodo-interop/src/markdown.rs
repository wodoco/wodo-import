//! Live Markdown → Yjs (TipTap) conversion.
//!
//! Converts Markdown source text into a TipTap-compatible `XmlFragment`, with
//! inline marks (bold, italic, strike, code) stored the way y-prosemirror
//! stores them. Importers write descriptions and document
//! content through it; MCP writes and templates go through
//! [`crate::rich_text_markdown`], which reads the editor's tags.
//!
//! The entry point is [`write_markdown_to_fragment`]. [`write_description`] is a
//! thin wrapper that clears and repopulates an item's `description` fragment in
//! place (preserving TipTap's binding to it). [`build_short_id_lookup`] builds
//! the `short_id → UUID` map used to resolve `[[WDO-42]]` item references via an
//! [`ItemResolver`].

use std::collections::HashMap;
use std::sync::Arc;

use yrs::types::Attrs;
use yrs::Any;

use crate::rich_text_markdown::write::{insert_nodes, Node};

/// Write description as TipTap XmlFragment, parsing markdown syntax.
///
/// Supports:
/// - `# Heading` (levels 1-6)
/// - Paragraphs (blank-line separated)
/// - `- bullet` or `* bullet` lists
/// - `- [ ]` / `- [x]` task lists
/// - `1. numbered` lists
/// - `> blockquote`
/// - ``` `​``language ... `​`` ``` code blocks
/// - `[[WDO-42]]` item references (requires resolver)
///
/// IMPORTANT: This function clears and repopulates the existing XmlFragment
/// rather than replacing it. This preserves TipTap's binding to the fragment,
/// allowing real-time sync to work correctly.
pub fn write_description(
    txn: &mut yrs::TransactionMut,
    item_map: &yrs::MapRef,
    content: &str,
    resolver: Option<ItemResolver<'_>>,
) -> Result<(), String> {
    use yrs::{Map, Out, XmlFragment, XmlFragmentPrelim};

    // Get or create the fragment, preserving TipTap's binding to it.
    let frag = match item_map.get(txn, "description") {
        Some(Out::YXmlFragment(existing)) => existing,
        _ => item_map.insert(txn, "description", XmlFragmentPrelim::default()),
    };

    // Clear existing content before writing.
    let len = frag.len(txn);
    if len > 0 {
        frag.remove_range(txn, 0, len);
    }

    write_markdown_to_fragment(txn, &frag, content, resolver);

    Ok(())
}

// =============================================================================
// Inline Formatting Parser
// =============================================================================

/// Represents a segment of text with optional formatting
#[derive(Debug, Clone)]
enum TextSegment<'a> {
    Plain(&'a str),
    Bold(&'a str),
    Italic(&'a str),
    /// Both marks on one span: `***text***`, or nesting (`*a **b** c*`,
    /// `**a *b* c**`). Both marks on one run.
    BoldItalic(&'a str),
    Strike(&'a str),
    Code(&'a str),
    /// Hyperlink `[text](href)` — rendered as a `link` mark over `text`.
    Link {
        text: &'a str,
        href: &'a str,
    },
    /// Image `![alt](src)` — rendered as an inline `image` element node.
    Image {
        alt: &'a str,
        src: &'a str,
    },
    /// Item reference by short_id (e.g., [[WDO-42]] or [[42]])
    ItemRef(i64),
}

/// The text node of a block, then its embeds (simplified: not at their exact
/// place in the text).
fn inline_nodes(text: &str, resolver: Option<ItemResolver<'_>>) -> Vec<Node> {
    let mut runs: Vec<(String, Attrs)> = Vec::new();
    let mut items = Vec::new();
    let mut images = Vec::new();

    for segment in parse_inline_formatting(text) {
        // A mark is stored under its name, `true` or a map of its attributes
        let on = |name: &str| (Arc::from(name), Any::Bool(true));
        let (text, marks) = match segment {
            TextSegment::Plain(s) => (s, vec![]),
            TextSegment::Bold(s) => (s, vec![on("bold")]),
            TextSegment::Italic(s) => (s, vec![on("italic")]),
            TextSegment::BoldItalic(s) => (s, vec![on("bold"), on("italic")]),
            TextSegment::Strike(s) => (s, vec![on("strike")]),
            TextSegment::Code(s) => (s, vec![on("code")]),
            TextSegment::Link { text, href } => {
                let attrs = HashMap::from([("href".to_string(), Any::String(href.into()))]);
                (text, vec![("link".into(), Any::Map(Arc::new(attrs)))])
            }
            TextSegment::Image { alt, src } => {
                images.push(image(src, alt));
                continue;
            }
            TextSegment::ItemRef(short_id) => {
                if let Some(id) = resolver.and_then(|resolve| resolve(short_id)) {
                    items.push(element("itemEmbed", &[("itemId", &id.to_string())], vec![]));
                }
                continue;
            }
        };
        let marks: Attrs = marks.into_iter().collect();
        match runs.last_mut() {
            Some((last, same)) if *same == marks => last.push_str(text),
            _ => runs.push((text.to_string(), marks)),
        }
    }

    let mut nodes = vec![Node::Text(runs)];
    nodes.append(&mut items);
    nodes.append(&mut images);
    nodes
}

fn element(tag: &str, attrs: &[(&str, &str)], children: Vec<Node>) -> Node {
    Node::Element {
        tag: tag.to_string(),
        attrs: attrs
            .iter()
            .map(|(name, value)| (name.to_string(), Any::String((*value).into())))
            .collect(),
        children,
    }
}

fn image(src: &str, alt: &str) -> Node {
    let attrs = [("src", src), ("alt", alt)];
    let attrs = if alt.is_empty() { &attrs[..1] } else { &attrs };
    element("image", attrs, vec![])
}

/// A paragraph, without a text node when there is no text
fn paragraph(text: &str, resolver: Option<ItemResolver<'_>>) -> Node {
    let children = if text.is_empty() {
        vec![]
    } else {
        inline_nodes(text, resolver)
    };
    element("paragraph", &[], children)
}

/// Write markdown content at the start of an XmlFragment, with marks stored
/// the way y-prosemirror stores them.
///
/// Supports:
/// - `# Heading` (levels 1-6)
/// - Paragraphs (blank-line separated)
/// - `- bullet` or `* bullet` lists
/// - `- [ ]` / `- [x]` task lists
/// - `1. numbered` lists
/// - `> blockquote`
/// - ``` `​``language ... `​`` ``` code blocks
/// - GFM tables: `| header | header |` with `| --- | --- |` separator
/// - Inline formatting: **bold**, *italic*, ~~strike~~, `code`, and
///   bold+italic (`***both***`, `*a **b** c*`, `**a *b* c**`)
/// - `[[WDO-42]]` item references (requires resolver)
pub fn write_markdown_to_fragment(
    txn: &mut yrs::TransactionMut,
    frag: &yrs::XmlFragmentRef,
    content: &str,
    resolver: Option<ItemResolver<'_>>,
) {
    insert_nodes(txn, frag, 0, &parse_blocks(content, resolver));
}

/// Parse markdown into its blocks.
fn parse_blocks(content: &str, resolver: Option<ItemResolver<'_>>) -> Vec<Node> {
    let mut lines = content.lines().peekable();
    let mut blocks = Vec::new();
    let mut padding = MAX_TABLE_PADDING;

    while let Some(line) = lines.next() {
        // Skip empty lines between blocks
        if line.trim().is_empty() {
            continue;
        }

        // 1. Try to parse as heading: # ## ### etc.
        if let Some((level, text)) = try_parse_heading_line(line) {
            blocks.push(element(
                "heading",
                &[("level", &level.to_string())],
                inline_nodes(text, resolver),
            ));
            continue;
        }

        // 2. Code block: ```language
        if line.trim_start().starts_with("```") {
            blocks.push(code_block(line, &mut lines));
            continue;
        }

        // 3. Task list: - [ ] or - [x] (must check BEFORE bullet list)
        if is_task_list_start(line) {
            blocks.push(task_list(line, &mut lines, resolver));
            continue;
        }

        // 4. Bullet list: - or *
        if line.trim_start().starts_with("- ") || line.trim_start().starts_with("* ") {
            blocks.push(bullet_list(line, &mut lines, resolver));
            continue;
        }

        // 5. Ordered list: 1. 2. etc.
        if is_ordered_list_start(line) {
            blocks.push(ordered_list(line, &mut lines, resolver));
            continue;
        }

        // 6. Blockquote: >
        if line.trim_start().starts_with("> ") || line.trim() == ">" {
            blocks.push(blockquote(line, &mut lines, resolver));
            continue;
        }

        // 7. Table: line with pipe(s), next line is a valid separator
        if line.contains('|') {
            if let Some(next_line) = lines.peek() {
                if let Some(sep_cols) = scan_table_separator(next_line) {
                    let header_cells = split_table_row(line);
                    if header_cells.len() == sep_cols {
                        lines.next(); // consume separator
                        blocks.push(table(&header_cells, &mut padding, &mut lines, resolver));
                        continue;
                    }
                }
            }
        }

        // 7b. Standalone image line `![alt](src)` → a BLOCK-level `image`
        // element (fragment sibling). The editor's image node is block-level
        // (`inline: false`); nested in a paragraph it is schema-invalid and
        // ProseMirror silently drops it on load.
        if let Some((alt, src)) = try_parse_standalone_image(line) {
            blocks.push(image(src, alt));
            continue;
        }

        // 8. Default: paragraph — GFM soft wrap: consecutive plain lines are
        // ONE paragraph until a blank line or block construct interrupts.
        // Joining before inline parsing also lets marks span source line
        // breaks (`**bold\nacross lines**`).
        let mut paragraph = line.trim().to_string();
        while let Some(next) = lines.peek() {
            if interrupts_paragraph(next) {
                break;
            }
            paragraph.push(' ');
            paragraph.push_str(next.trim());
            lines.next();
        }
        blocks.push(element(
            "paragraph",
            &[],
            inline_nodes(&paragraph, resolver),
        ));
    }
    blocks
}

/// Whether a line ends paragraph/list-item accumulation (GFM soft wrap): a
/// blank line or the start of any block construct. Pipe-containing lines
/// interrupt so a following `| --- |` separator can still begin a table
/// (a lone pipe-line that turns out not to be a table simply starts a new
/// paragraph — harmless).
fn interrupts_paragraph(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty()
        || try_parse_heading_line(line).is_some()
        || trimmed.starts_with("```")
        || is_task_list_start(line)
        || trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || is_ordered_list_start(line)
        || trimmed.starts_with('>')
        || line.contains('|')
        || try_parse_standalone_image(line).is_some()
}

/// Consume GFM lazy-continuation lines of a list item: indented, non-empty,
/// and not themselves a block construct or new list marker. Returns the item
/// text with continuations joined by single spaces.
fn take_list_item_continuations<'a>(
    first_text: &str,
    lines: &mut std::iter::Peekable<std::str::Lines<'a>>,
) -> String {
    let mut text = first_text.trim_end().to_string();
    while let Some(next) = lines.peek() {
        let is_indented = next.starts_with(' ') || next.starts_with('\t');
        if !is_indented || interrupts_paragraph(next) {
            break;
        }
        text.push(' ');
        text.push_str(next.trim());
        lines.next();
    }
    text
}

/// Try to parse a line as a heading.
/// Returns (level, text) if it's a valid heading, None otherwise.
/// A line that is exactly one markdown image `![alt](src)` (nothing else), for
/// block-level emission. Returns `(alt, src)`.
fn try_parse_standalone_image(line: &str) -> Option<(&str, &str)> {
    let t = line.trim();
    let rest = t.strip_prefix("![")?;
    let close = rest.find("](")?;
    let alt = &rest[..close];
    let src = rest[close + 2..].strip_suffix(')')?;
    // Reject mixed/nested content so only a lone image matches.
    if alt.contains(['[', ']']) || src.is_empty() || src.contains([')', '(']) {
        return None;
    }
    Some((alt, src))
}

fn try_parse_heading_line(line: &str) -> Option<(u8, &str)> {
    let trimmed = line.trim();
    if !trimmed.starts_with('#') {
        return None;
    }

    let level = trimmed.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }

    // Must have space after #s (e.g., "# Heading" not "#Heading")
    let rest = &trimmed[level..];
    if !rest.starts_with(' ') && !rest.is_empty() {
        return None;
    }

    let text = rest.trim_start();
    Some((level as u8, text))
}

/// A code block (no inline formatting in code blocks).
fn code_block<'a>(first_line: &str, lines: &mut std::iter::Peekable<std::str::Lines<'a>>) -> Node {
    // Extract language from ```lang
    let lang = first_line.trim().strip_prefix("```").unwrap_or("").trim();

    // Collect lines until closing ```
    let mut code_lines = Vec::new();
    for line in lines.by_ref() {
        if line.trim() == "```" {
            break;
        }
        code_lines.push(line);
    }
    let code = code_lines.join("\n");

    let attrs = [("language", lang)];
    let attrs = if lang.is_empty() { &[][..] } else { &attrs };
    let children = if code.is_empty() {
        vec![]
    } else {
        vec![Node::Text(vec![(code, Attrs::new())])]
    };
    element("codeBlock", attrs, children)
}

/// A bullet list.
fn bullet_list<'a>(
    first_line: &str,
    lines: &mut std::iter::Peekable<std::str::Lines<'a>>,
    resolver: Option<ItemResolver<'_>>,
) -> Node {
    // Collect all bullet items
    let mut items = Vec::new();

    // Extract text from first line
    let first_text = first_line
        .trim()
        .strip_prefix("- ")
        .or_else(|| first_line.trim().strip_prefix("* "))
        .unwrap_or(first_line.trim());
    items.push(take_list_item_continuations(first_text, lines));

    // Collect consecutive bullet items (with lazy continuations)
    while let Some(line) = lines.peek() {
        let trimmed = line.trim();
        // Stop if we hit a task list item (they look similar but are different)
        if is_task_list_start(line) {
            break;
        }
        if let Some(text) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let text = text.to_string();
            lines.next();
            items.push(take_list_item_continuations(&text, lines));
        } else {
            break;
        }
    }

    let items = items
        .iter()
        .map(|text| element("listItem", &[], vec![paragraph(text, resolver)]))
        .collect();
    element("bulletList", &[], items)
}

/// An ordered list.
fn ordered_list<'a>(
    first_line: &str,
    lines: &mut std::iter::Peekable<std::str::Lines<'a>>,
    resolver: Option<ItemResolver<'_>>,
) -> Node {
    // Collect all ordered items
    let mut items = Vec::new();

    // Extract text from first line
    items.push(take_list_item_continuations(
        extract_ordered_list_text(first_line),
        lines,
    ));

    // Collect consecutive numbered items (with lazy continuations)
    while let Some(line) = lines.peek() {
        if is_ordered_list_start(line) {
            let text = extract_ordered_list_text(line).to_string();
            lines.next();
            items.push(take_list_item_continuations(&text, lines));
        } else {
            break;
        }
    }

    let items = items
        .iter()
        .map(|text| element("listItem", &[], vec![paragraph(text, resolver)]))
        .collect();
    element("orderedList", &[("start", "1")], items)
}

/// A task list.
fn task_list<'a>(
    first_line: &str,
    lines: &mut std::iter::Peekable<std::str::Lines<'a>>,
    resolver: Option<ItemResolver<'_>>,
) -> Node {
    // Collect all task items: (text, checked)
    let mut items: Vec<(String, bool)> = Vec::new();

    // Extract from first line
    let (text, checked) = extract_task_item(first_line);
    items.push((take_list_item_continuations(text, lines), checked));

    // Collect consecutive task list items (with lazy continuations)
    while let Some(line) = lines.peek() {
        if is_task_list_start(line) {
            let (text, checked) = extract_task_item(line);
            let text = text.to_string();
            lines.next();
            items.push((take_list_item_continuations(&text, lines), checked));
        } else {
            break;
        }
    }

    let items = items
        .iter()
        .map(|(text, checked)| {
            let checked = [("checked", if *checked { "true" } else { "false" })];
            element("taskItem", &checked, vec![paragraph(text, resolver)])
        })
        .collect();
    element("taskList", &[], items)
}

/// A blockquote.
fn blockquote<'a>(
    first_line: &str,
    lines: &mut std::iter::Peekable<std::str::Lines<'a>>,
    resolver: Option<ItemResolver<'_>>,
) -> Node {
    // Collect all blockquote lines
    let mut quote_lines = Vec::new();

    // Extract text from first line
    let first_text = first_line
        .trim()
        .strip_prefix("> ")
        .or_else(|| first_line.trim().strip_prefix(">"))
        .unwrap_or(first_line.trim());
    quote_lines.push(first_text.to_string());

    // Collect consecutive blockquote lines
    while let Some(line) = lines.peek() {
        let trimmed = line.trim();
        if let Some(text) = trimmed.strip_prefix("> ") {
            quote_lines.push(text.to_string());
            lines.next();
        } else if trimmed.starts_with('>') {
            // Handle ">" with no text after
            quote_lines.push(String::new());
            lines.next();
        } else {
            break;
        }
    }

    // Each line becomes a paragraph inside the blockquote
    let paragraphs = quote_lines
        .iter()
        .map(|text| paragraph(text, resolver))
        .collect();
    element("blockquote", &[], paragraphs)
}

/// The cells a text's tables may be padded with. A row of two characters in a
/// wide table would otherwise turn into thousands of cells. Past this, rows
/// stay short, and the editor adds the cells.
const MAX_TABLE_PADDING: usize = 1000;

/// A table from parsed header cells and subsequent data rows.
fn table<'a>(
    header_cells: &[String],
    padding: &mut usize,
    lines: &mut std::iter::Peekable<std::str::Lines<'a>>,
    resolver: Option<ItemResolver<'_>>,
) -> Node {
    // Colspan and rowspan are left to the editor's defaults of 1: an attribute
    // written here is a string, where the editor expects a number.
    let cell = |tag: &str, text: &str| element(tag, &[], vec![paragraph(text, resolver)]);
    let header = header_cells.iter().map(|text| cell("tableHeader", text));
    let mut rows = vec![element("tableRow", &[], header.collect())];

    // Data rows — consume until blank line or line without pipes
    while let Some(line) = lines.peek() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains('|') {
            break;
        }

        let cells = split_table_row(line);
        if cells.is_empty() {
            break;
        }
        lines.next();
        let missing = header_cells.len().saturating_sub(cells.len());
        let missing = missing.min(*padding);
        *padding -= missing;
        let texts = cells.iter().take(header_cells.len()).map(String::as_str);
        let texts = texts.chain(std::iter::repeat_n("", missing));
        let cells = texts.map(|text| cell("tableCell", text)).collect();
        rows.push(element("tableRow", &[], cells));
    }
    element("table", &[], rows)
}

/// How far the `]]` of an item reference is looked for
const MAX_ITEM_REFERENCE: usize = 64;

/// Parse item reference content from [[...]] syntax.
/// Accepts formats: "WDO-42", "42", "PREFIX-123"
/// Returns the short_id number if valid.
fn parse_item_reference(content: &str) -> Option<i64> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Try parsing as plain number first: [[42]]
    if let Ok(num) = trimmed.parse::<i64>() {
        if num > 0 {
            return Some(num);
        }
    }

    // Try parsing as PREFIX-NUMBER format: [[WDO-42]]
    // The dash must not be at the start (to avoid parsing "-1" as prefix "")
    if let Some(dash_pos) = trimmed.rfind('-') {
        if dash_pos > 0 {
            let number_part = &trimmed[dash_pos + 1..];
            if let Ok(num) = number_part.parse::<i64>() {
                if num > 0 {
                    return Some(num);
                }
            }
        }
    }

    None
}

/// The next `]` and `)` in a text, kept between lookups. Without that, a text
/// of nothing but `[` would be searched to its end for each of them.
#[derive(Default)]
struct NextClose {
    bracket: usize,
    paren: usize,
}

impl NextClose {
    /// The first `close` at or after `from`, where `known` is the last answer
    fn find(known: &mut usize, text: &str, from: usize, close: char) -> Option<usize> {
        if *known < from {
            *known = text[from..].find(close).map_or(usize::MAX, |at| from + at);
        }
        (*known != usize::MAX).then_some(*known)
    }
}

/// Parse a markdown `[label](url)` whose `[` is at `open`.
///
/// Returns `(label, url, end)` where `end` is just after the `)`. Basic only:
/// no titles, no nested/escaped brackets in the label (the first `]` ends it),
/// and the url runs to the first `)`. Returns `None` if the shape doesn't match.
fn parse_link_like<'a>(
    text: &'a str,
    open: usize,
    next: &mut NextClose,
) -> Option<(&'a str, &'a str, usize)> {
    if !text[open..].starts_with('[') {
        return None;
    }
    let label_end = NextClose::find(&mut next.bracket, text, open + 1, ']')?;
    // The `]` must be immediately followed by `(`.
    if !text[label_end + 1..].starts_with('(') {
        return None;
    }
    let url_start = label_end + 2;
    let url_end = NextClose::find(&mut next.paren, text, url_start, ')')?;
    let url = &text[url_start..url_end];
    (!url.is_empty()).then(|| (&text[open + 1..label_end], url, url_end + 1))
}

/// Parse text for inline markdown formatting: **bold**, *italic*, ~~strike~~,
/// `code`, [text](href) links, ![alt](src) images, [[item-ref]]. Bold and
/// italic may combine: `***both***` and one level of nesting (`*a **b** c*`,
/// `**a *b* c**`). Deeper GFM nesting (e.g. strike inside emphasis) and
/// `_underscore_` emphasis are not supported.
/// Returns segments that can be converted to XmlIn elements.
fn parse_inline_formatting(text: &str) -> Vec<TextSegment<'_>> {
    let mut segments = Vec::new();
    let mut remaining = text;
    let mut next = NextClose::default();

    while !remaining.is_empty() {
        // Try to match inline code first (highest priority, doesn't nest)
        if let Some(rest) = remaining.strip_prefix('`') {
            if let Some(end) = rest.find('`') {
                let code_content = &rest[..end];
                if !code_content.is_empty() {
                    segments.push(TextSegment::Code(code_content));
                    remaining = &rest[end + 1..];
                    continue;
                }
            }
        }

        // Try to match bold+italic (***text***). Must be checked before **
        // so the shared prefix doesn't split into Bold("*text") + a stray
        // star. Jira's ADF converter emits this form for text carrying both
        // marks.
        if let Some(rest) = remaining.strip_prefix("***") {
            if !rest.starts_with('*') {
                if let Some(end) = rest.find("***") {
                    let content = &rest[..end];
                    if !content.is_empty() && !content.contains('*') {
                        segments.push(TextSegment::BoldItalic(content));
                        remaining = &rest[end + 3..];
                        continue;
                    }
                }
            }
        }

        // Try to match bold (**text**). Nested `*italic*` inside is lifted
        // to bold+italic.
        if let Some(rest) = remaining.strip_prefix("**") {
            if let Some(end) = rest.find("**") {
                let bold_content = &rest[..end];
                if !bold_content.is_empty() {
                    push_bold_run(&mut segments, bold_content);
                    remaining = &rest[end + 2..];
                    continue;
                }
            }
        }

        // Try to match strikethrough (~~text~~)
        if let Some(rest) = remaining.strip_prefix("~~") {
            if let Some(end) = rest.find("~~") {
                let strike_content = &rest[..end];
                if !strike_content.is_empty() {
                    segments.push(TextSegment::Strike(strike_content));
                    remaining = &rest[end + 2..];
                    continue;
                }
            }
        }

        // Try to match italic (*text*) - must check after ** to avoid
        // conflicts. The closing-delimiter search skips over nested
        // `**bold**` spans, so `*a **b** c*` italicizes the whole run with
        // "b" bold+italic.
        if let Some(rest) = remaining.strip_prefix('*') {
            // Make sure it's not ** (already handled above)
            if !rest.starts_with('*') {
                if let Some(end) = find_single_star(rest) {
                    if end > 0 {
                        push_italic_run(&mut segments, &rest[..end]);
                        remaining = &rest[end + 1..];
                        continue;
                    }
                }
            }
        }

        // Try to match an image (![alt](src)) BEFORE links and item refs, so
        // the leading `!` isn't mistaken for plain text + a link.
        if remaining.starts_with("![") {
            let open = text.len() - remaining.len() + 1;
            if let Some((alt, src, end)) = parse_link_like(text, open, &mut next) {
                segments.push(TextSegment::Image { alt, src });
                remaining = &text[end..];
                continue;
            }
        }

        // Try to match item reference ([[WDO-42]] or [[42]]) BEFORE plain links,
        // so `[[...]]` isn't mis-parsed as a `[text](url)` link.
        if let Some(rest) = remaining.strip_prefix("[[") {
            let near = &rest[..rest.floor_char_boundary(MAX_ITEM_REFERENCE)];
            if let Some(end) = near.find("]]") {
                let ref_content = &rest[..end];
                if let Some(short_id) = parse_item_reference(ref_content) {
                    segments.push(TextSegment::ItemRef(short_id));
                    remaining = &rest[end + 2..];
                    continue;
                }
            }
        }

        // Try to match a link ([text](href)). Must come after image + item ref.
        if remaining.starts_with('[') {
            let open = text.len() - remaining.len();
            if let Some((label, href, end)) = parse_link_like(text, open, &mut next) {
                if !label.is_empty() {
                    segments.push(TextSegment::Link { text: label, href });
                    remaining = &text[end..];
                    continue;
                }
            }
        }

        // No marker found at current position, consume one character as plain text
        // Find the next potential marker or end of string
        let next_marker = remaining
            .find(['*', '~', '`', '[', '!'])
            .unwrap_or(remaining.len());

        if next_marker > 0 {
            segments.push(TextSegment::Plain(&remaining[..next_marker]));
            remaining = &remaining[next_marker..];
        } else {
            // Edge case: marker character that didn't match a pattern
            segments.push(TextSegment::Plain(&remaining[..1]));
            remaining = &remaining[1..];
        }
    }

    segments
}

/// Position of the first `*` in `text` that is NOT part of a `**` pair — the
/// closing delimiter of an italic span that may contain bold. Byte scan is
/// safe: `*` is ASCII and never a UTF-8 continuation byte.
fn find_single_star(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'*' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                i += 2;
            } else {
                return Some(i);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Emit an italic span, lifting nested `**bold**` parts to bold+italic.
/// On an unpaired `**` the remainder is emitted as plain italic (stars
/// literal) — degraded, never dropped.
fn push_italic_run<'a>(segments: &mut Vec<TextSegment<'a>>, mut content: &'a str) {
    while let Some(open) = content.find("**") {
        let after = &content[open + 2..];
        let Some(close) = after.find("**") else { break };
        if close == 0 {
            break;
        }
        if open > 0 {
            segments.push(TextSegment::Italic(&content[..open]));
        }
        segments.push(TextSegment::BoldItalic(&after[..close]));
        content = &after[close + 2..];
    }
    if !content.is_empty() {
        segments.push(TextSegment::Italic(content));
    }
}

/// Emit a bold span, lifting nested `*italic*` parts to bold+italic.
fn push_bold_run<'a>(segments: &mut Vec<TextSegment<'a>>, mut content: &'a str) {
    while let Some(open) = content.find('*') {
        let after = &content[open + 1..];
        let Some(close) = after.find('*') else { break };
        if close == 0 {
            break;
        }
        if open > 0 {
            segments.push(TextSegment::Bold(&content[..open]));
        }
        segments.push(TextSegment::BoldItalic(&after[..close]));
        content = &after[close + 1..];
    }
    if !content.is_empty() {
        segments.push(TextSegment::Bold(content));
    }
}

/// Type alias for item reference resolver function.
/// Takes a short_id and returns the item's UUID if found.
pub type ItemResolver<'a> = &'a dyn Fn(i64) -> Option<uuid::Uuid>;

/// Build a short_id to UUID lookup map from a Y.js items map.
/// This extracts short_id and id from each item in the map.
pub fn build_short_id_lookup<T: yrs::ReadTxn>(
    txn: &T,
    items_map: &yrs::MapRef,
) -> std::collections::HashMap<i64, uuid::Uuid> {
    use yrs::{Any, Map, Out};

    let mut lookup = std::collections::HashMap::new();

    for (_key, value) in items_map.iter(txn) {
        if let Out::YMap(item_map) = value {
            // Get short_id
            let short_id = match item_map.get(txn, "short_id") {
                Some(Out::Any(Any::BigInt(id))) => Some(id),
                Some(Out::Any(Any::Number(n))) => Some(n as i64),
                _ => None,
            };

            // Get id (UUID string)
            let uuid = match item_map.get(txn, "id") {
                Some(Out::Any(Any::String(s))) => uuid::Uuid::parse_str(s.as_ref()).ok(),
                _ => None,
            };

            if let (Some(sid), Some(uid)) = (short_id, uuid) {
                lookup.insert(sid, uid);
            }
        }
    }

    lookup
}

fn is_ordered_list_start(line: &str) -> bool {
    let trimmed = line.trim();
    // Match patterns like "1. ", "2. ", "10. " etc.
    if let Some(dot_pos) = trimmed.find(". ") {
        let prefix = &trimmed[..dot_pos];
        return prefix.chars().all(|c| c.is_ascii_digit()) && !prefix.is_empty();
    }
    false
}

fn extract_ordered_list_text(line: &str) -> &str {
    let trimmed = line.trim();
    if let Some(dot_pos) = trimmed.find(". ") {
        &trimmed[dot_pos + 2..]
    } else {
        trimmed
    }
}

/// Check if a line is a valid GFM table separator row.
/// Valid separators contain only `|`, `-`, `:`, and space.
/// Each column must have at least one `-`, and at least one `|` is required.
/// Returns the number of columns if valid, None otherwise.
fn scan_table_separator(line: &str) -> Option<usize> {
    let trimmed = line.trim();

    if !trimmed.contains('|') || !trimmed.contains('-') {
        return None;
    }

    // Only allowed characters
    if trimmed.chars().any(|c| !matches!(c, '|' | '-' | ':' | ' ')) {
        return None;
    }

    let cells = split_table_row(trimmed);
    if cells.is_empty() {
        return None;
    }

    // Each column must have at least one dash
    for cell in &cells {
        if !cell.contains('-') {
            return None;
        }
    }

    Some(cells.len())
}

/// Split a table row by unescaped `|`, handling leading/trailing border pipes.
/// `\|` inside a cell produces a literal `|`.
fn split_table_row(line: &str) -> Vec<String> {
    let mut s = line.trim();

    // Strip leading border pipe
    if let Some(rest) = s.strip_prefix('|') {
        s = rest;
    }
    // Strip trailing border pipe (only if not escaped)
    if s.ends_with('|') && !s.ends_with("\\|") {
        s = &s[..s.len() - 1];
        s = s.trim_end();
    }

    // Split remaining by unescaped pipes
    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = s.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek() == Some(&'|') {
            current.push('|');
            chars.next();
        } else if ch == '|' {
            cells.push(current.trim().to_string());
            current = String::new();
        } else {
            current.push(ch);
        }
    }
    cells.push(current.trim().to_string());

    cells
}

/// Check if line is a task list item: `- [ ]` (unchecked) or `- [x]`/`- [X]` (checked)
fn is_task_list_start(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("- [ ] ")
        || trimmed.starts_with("- [x] ")
        || trimmed.starts_with("- [X] ")
        || trimmed == "- [ ]"
        || trimmed == "- [x]"
        || trimmed == "- [X]"
}

/// Extract text and checked state from a task list item line
fn extract_task_item(line: &str) -> (&str, bool) {
    let trimmed = line.trim();
    if let Some(text) = trimmed.strip_prefix("- [ ] ") {
        (text, false)
    } else if let Some(text) = trimmed.strip_prefix("- [x] ") {
        (text, true)
    } else if let Some(text) = trimmed.strip_prefix("- [X] ") {
        (text, true)
    } else if trimmed == "- [ ]" {
        ("", false)
    } else if trimmed == "- [x]" || trimmed == "- [X]" {
        ("", true)
    } else {
        (trimmed, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // =========================================================================
    // Inline Formatting Parser Tests
    // =========================================================================

    #[test]
    fn test_parse_inline_formatting_plain_text() {
        let segments = parse_inline_formatting("Hello world");
        assert_eq!(segments.len(), 1);
        assert!(matches!(segments[0], TextSegment::Plain("Hello world")));
    }

    #[test]
    fn test_parse_inline_formatting_bold() {
        let segments = parse_inline_formatting("Hello **bold** world");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::Plain("Hello ")));
        assert!(matches!(segments[1], TextSegment::Bold("bold")));
        assert!(matches!(segments[2], TextSegment::Plain(" world")));
    }

    #[test]
    fn test_parse_inline_formatting_italic_containing_bold() {
        // The persona-doc shape that shipped broken: an italic span with a
        // bold run inside. Must NOT fall apart into literal stars.
        let segments =
            parse_inline_formatting("*Pinned to the **Maya (first-timer)** label value.*");
        assert_eq!(segments.len(), 3, "got: {segments:?}");
        assert!(matches!(segments[0], TextSegment::Italic("Pinned to the ")));
        assert!(matches!(
            segments[1],
            TextSegment::BoldItalic("Maya (first-timer)")
        ));
        assert!(matches!(segments[2], TextSegment::Italic(" label value.")));
    }

    #[test]
    fn test_parse_inline_formatting_bold_containing_italic() {
        let segments = parse_inline_formatting("**a *b* c**");
        assert_eq!(segments.len(), 3, "got: {segments:?}");
        assert!(matches!(segments[0], TextSegment::Bold("a ")));
        assert!(matches!(segments[1], TextSegment::BoldItalic("b")));
        assert!(matches!(segments[2], TextSegment::Bold(" c")));
    }

    #[test]
    fn test_parse_inline_formatting_triple_star() {
        // Jira's ADF converter emits ***text*** for strong+em text nodes.
        let segments = parse_inline_formatting("both ***marks*** here");
        assert_eq!(segments.len(), 3, "got: {segments:?}");
        assert!(matches!(segments[0], TextSegment::Plain("both ")));
        assert!(matches!(segments[1], TextSegment::BoldItalic("marks")));
        assert!(matches!(segments[2], TextSegment::Plain(" here")));
    }

    #[test]
    fn test_bold_italic_is_one_run_with_both_marks() {
        let nodes = inline_nodes("***x***", None);
        let [Node::Text(runs)] = nodes.as_slice() else {
            panic!("one text node, got {nodes:?}")
        };
        let [(text, marks)] = runs.as_slice() else {
            panic!("one run, got {runs:?}")
        };
        assert_eq!(text, "x");
        assert_eq!(marks.len(), 2);
        assert!(marks.contains_key("bold") && marks.contains_key("italic"));
    }

    #[test]
    fn test_parse_inline_formatting_italic() {
        let segments = parse_inline_formatting("Hello *italic* world");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::Plain("Hello ")));
        assert!(matches!(segments[1], TextSegment::Italic("italic")));
        assert!(matches!(segments[2], TextSegment::Plain(" world")));
    }

    #[test]
    fn test_parse_inline_formatting_strikethrough() {
        let segments = parse_inline_formatting("Hello ~~strike~~ world");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::Plain("Hello ")));
        assert!(matches!(segments[1], TextSegment::Strike("strike")));
        assert!(matches!(segments[2], TextSegment::Plain(" world")));
    }

    #[test]
    fn test_parse_inline_formatting_code() {
        let segments = parse_inline_formatting("Hello `code` world");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::Plain("Hello ")));
        assert!(matches!(segments[1], TextSegment::Code("code")));
        assert!(matches!(segments[2], TextSegment::Plain(" world")));
    }

    #[test]
    fn test_parse_inline_formatting_multiple_formats() {
        let segments = parse_inline_formatting("**bold** and *italic* and `code`");
        assert_eq!(segments.len(), 5);
        assert!(matches!(segments[0], TextSegment::Bold("bold")));
        assert!(matches!(segments[1], TextSegment::Plain(" and ")));
        assert!(matches!(segments[2], TextSegment::Italic("italic")));
        assert!(matches!(segments[3], TextSegment::Plain(" and ")));
        assert!(matches!(segments[4], TextSegment::Code("code")));
    }

    #[test]
    fn test_parse_inline_formatting_unclosed_bold() {
        // Unclosed markers should be treated as plain text
        let segments = parse_inline_formatting("Hello **unclosed");
        // The ** doesn't match, so it gets treated character by character
        assert!(!segments.is_empty());
        // Should contain the original text as plain segments
    }

    #[test]
    fn test_parse_inline_formatting_empty_markers_ignored() {
        // Empty markers like ** ** or `` should not create empty formatted segments
        let segments = parse_inline_formatting("test ** ** test");
        // The ** ** has space inside which IS content, so it creates a bold with space
        // But truly empty like **** would be plain
        assert!(!segments.is_empty());
    }

    #[test]
    fn test_parse_inline_formatting_code_with_special_chars() {
        // Code blocks should preserve content literally
        let segments = parse_inline_formatting("Use `**not bold**` for emphasis");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::Plain("Use ")));
        assert!(matches!(segments[1], TextSegment::Code("**not bold**")));
        assert!(matches!(segments[2], TextSegment::Plain(" for emphasis")));
    }

    #[test]
    fn test_parse_inline_formatting_adjacent_formats() {
        let segments = parse_inline_formatting("**bold***italic*");
        assert_eq!(segments.len(), 2);
        assert!(matches!(segments[0], TextSegment::Bold("bold")));
        assert!(matches!(segments[1], TextSegment::Italic("italic")));
    }

    #[test]
    fn test_parse_inline_formatting_at_boundaries() {
        // Format at start
        let segments = parse_inline_formatting("**bold** text");
        assert_eq!(segments.len(), 2);
        assert!(matches!(segments[0], TextSegment::Bold("bold")));

        // Format at end
        let segments = parse_inline_formatting("text **bold**");
        assert_eq!(segments.len(), 2);
        assert!(matches!(segments[1], TextSegment::Bold("bold")));

        // Only format
        let segments = parse_inline_formatting("**only bold**");
        assert_eq!(segments.len(), 1);
        assert!(matches!(segments[0], TextSegment::Bold("only bold")));
    }

    // =========================================================================
    // XML serialization helpers (for write_markdown_to_fragment golden tests)
    // =========================================================================

    /// Serialize XmlFragment to XML string for comparison with golden references.
    /// This walks the Y.js document tree and produces XML like Tiptap does.
    fn serialize_xml_fragment_to_string<R: yrs::ReadTxn>(
        txn: &R,
        frag: &yrs::XmlFragmentRef,
    ) -> String {
        use yrs::XmlFragment;

        let mut result = String::new();
        for child in frag.children(txn) {
            serialize_xml_node(txn, &child, &mut result);
        }
        result
    }

    fn serialize_xml_node<R: yrs::ReadTxn>(txn: &R, node: &yrs::XmlOut, result: &mut String) {
        use yrs::{GetString, Xml, XmlFragment, XmlOut};

        match node {
            XmlOut::Element(elem) => {
                let tag = elem.tag();
                result.push('<');
                result.push_str(&tag);

                // Add attributes if any
                for (key, value) in elem.attributes(txn) {
                    result.push(' ');
                    result.push_str(key);
                    result.push_str("=\"");
                    result.push_str(&value);
                    result.push('"');
                }
                result.push('>');

                // Serialize children
                for child in elem.children(txn) {
                    serialize_xml_node(txn, &child, result);
                }

                result.push_str("</");
                result.push_str(&tag);
                result.push('>');
            }
            XmlOut::Text(text) => {
                result.push_str(&text.get_string(txn));
            }
            XmlOut::Fragment(frag) => {
                for child in frag.children(txn) {
                    serialize_xml_node(txn, &child, result);
                }
            }
        }
    }

    /// Create a Y.js document with markdown using write_markdown_to_fragment (production code path)
    /// and return the serialized XML. This tests the actual code used for MCP comments.
    fn write_markdown_to_fragment_xml(markdown: &str) -> String {
        use yrs::{Doc, Map, Transact, WriteTxn, XmlFragmentPrelim};

        let doc = Doc::new();
        let mut txn = doc.transact_mut();

        let root = txn.get_or_insert_map("test");
        let frag: yrs::XmlFragmentRef =
            root.insert(&mut txn, "content", XmlFragmentPrelim::default());

        // Use the production function
        write_markdown_to_fragment(&mut txn, &frag, markdown, None);

        serialize_xml_fragment_to_string(&txn, &frag)
    }

    #[test]
    fn test_write_markdown_to_fragment() {
        // Test the new write_markdown_to_fragment function that uses format() API
        use yrs::{Doc, GetString, Map, Transact, WriteTxn, XmlFragmentPrelim};

        let markdown = "**Completed**: Fixed the issue.\n\nBoth `code1` and `code2` work.";

        let doc = Doc::new();
        let mut txn = doc.transact_mut();

        let root = txn.get_or_insert_map("test");
        let frag: yrs::XmlFragmentRef =
            root.insert(&mut txn, "content", XmlFragmentPrelim::default());

        // Use the new function
        write_markdown_to_fragment(&mut txn, &frag, markdown, None);

        // Check the output
        let result = frag.get_string(&txn);
        println!("write_markdown_to_fragment result: {}", result);

        // Should contain properly formatted marks
        assert!(
            result.contains("<bold>Completed</bold>"),
            "Expected <bold>Completed</bold>, got: {}",
            result
        );
        assert!(
            result.contains("<code>code1</code>"),
            "Expected <code>code1</code>, got: {}",
            result
        );
        assert!(
            result.contains("<code>code2</code>"),
            "Expected <code>code2</code>, got: {}",
            result
        );
    }

    #[test]
    fn test_xmltext_format_api() {
        // Test using XmlText.format() API which is how y-prosemirror stores marks
        use std::collections::HashMap;
        use yrs::types::xml::XmlIn;
        use yrs::{
            Any, Doc, GetString, Map, Text, Transact, WriteTxn, XmlElementPrelim, XmlFragment,
            XmlTextPrelim,
        };

        let doc = Doc::new();
        let mut txn = doc.transact_mut();

        // Create a paragraph element
        let root = txn.get_or_insert_map("test");
        let para_prelim = XmlElementPrelim::new("paragraph", Vec::<XmlIn>::new());
        let para: yrs::XmlElementRef = root.insert(&mut txn, "para", para_prelim);

        // Insert text into paragraph using XmlFragment trait
        let text_ref: yrs::XmlTextRef =
            para.insert(&mut txn, 0, XmlTextPrelim::new("Hello bold world"));

        // Apply bold formatting to "bold" (positions 6-10)
        let mut attrs = HashMap::new();
        attrs.insert("bold".into(), Any::Bool(true));
        text_ref.format(&mut txn, 6, 4, attrs.into());

        // Check what get_string produces
        let result = para.get_string(&txn);
        println!("XmlText with format() result: {}", result);

        // Should contain <bold>bold</bold>
        assert!(
            result.contains("<bold>bold</bold>"),
            "Expected <bold>bold</bold>, got: {}",
            result
        );
    }

    // =========================================================================
    // Item Reference Parsing Tests
    // =========================================================================

    #[test]
    fn test_parse_item_reference_plain_number() {
        assert_eq!(parse_item_reference("42"), Some(42));
        assert_eq!(parse_item_reference("1"), Some(1));
        assert_eq!(parse_item_reference("12345"), Some(12345));
    }

    #[test]
    fn test_parse_item_reference_with_prefix() {
        assert_eq!(parse_item_reference("WDO-42"), Some(42));
        assert_eq!(parse_item_reference("ABC-123"), Some(123));
        assert_eq!(parse_item_reference("PROJECT-1"), Some(1));
    }

    #[test]
    fn test_parse_item_reference_with_whitespace() {
        assert_eq!(parse_item_reference(" 42 "), Some(42));
        assert_eq!(parse_item_reference(" WDO-42 "), Some(42));
    }

    #[test]
    fn test_parse_item_reference_invalid() {
        assert_eq!(parse_item_reference(""), None);
        assert_eq!(parse_item_reference("abc"), None);
        assert_eq!(parse_item_reference("0"), None);
        assert_eq!(parse_item_reference("-1"), None);
        assert_eq!(parse_item_reference("WDO-"), None);
        assert_eq!(parse_item_reference("WDO-abc"), None);
    }

    #[test]
    fn test_parse_inline_formatting_item_ref() {
        let segments = parse_inline_formatting("See [[WDO-42]] for details");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::Plain("See ")));
        assert!(matches!(segments[1], TextSegment::ItemRef(42)));
        assert!(matches!(segments[2], TextSegment::Plain(" for details")));
    }

    #[test]
    fn test_parse_inline_formatting_item_ref_plain_number() {
        let segments = parse_inline_formatting("Check [[123]]");
        assert_eq!(segments.len(), 2);
        assert!(matches!(segments[0], TextSegment::Plain("Check ")));
        assert!(matches!(segments[1], TextSegment::ItemRef(123)));
    }

    #[test]
    fn test_parse_inline_formatting_multiple_item_refs() {
        let segments = parse_inline_formatting("[[1]] and [[2]]");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::ItemRef(1)));
        assert!(matches!(segments[1], TextSegment::Plain(" and ")));
        assert!(matches!(segments[2], TextSegment::ItemRef(2)));
    }

    #[test]
    fn test_parse_inline_formatting_item_ref_with_formatting() {
        let segments = parse_inline_formatting("**bold** and [[42]]");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::Bold("bold")));
        assert!(matches!(segments[1], TextSegment::Plain(" and ")));
        assert!(matches!(segments[2], TextSegment::ItemRef(42)));
    }

    // =========================================================================
    // Link & Image Parsing Tests
    // =========================================================================

    #[test]
    fn test_parse_inline_formatting_link() {
        let segments = parse_inline_formatting("See [Wodo](https://wodo.dev) now");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::Plain("See ")));
        assert!(matches!(
            segments[1],
            TextSegment::Link {
                text: "Wodo",
                href: "https://wodo.dev"
            }
        ));
        assert!(matches!(segments[2], TextSegment::Plain(" now")));
    }

    #[test]
    fn test_parse_inline_formatting_image() {
        let segments = parse_inline_formatting("![pic](/api/spaces/X/attachments/Y)");
        assert_eq!(segments.len(), 1);
        assert!(matches!(
            segments[0],
            TextSegment::Image {
                alt: "pic",
                src: "/api/spaces/X/attachments/Y"
            }
        ));
    }

    #[test]
    fn test_standalone_image_is_block_not_paragraph() {
        // The editor's `image` node is block-level (inline:false): a lone image
        // line must be a fragment sibling, NOT nested in a paragraph (ProseMirror
        // drops a schema-invalid inline image). Regression for MTR-5's missing
        // inline image.
        let xml = write_markdown_to_fragment_xml("![pic](/api/spaces/X/attachments/Y)");
        assert!(xml.contains("<image"), "block image element present: {xml}");
        assert!(
            xml.contains("/api/spaces/X/attachments/Y"),
            "src carried: {xml}"
        );
        assert!(
            !xml.contains("paragraph"),
            "lone image must not be wrapped in a paragraph: {xml}"
        );
    }

    #[test]
    fn test_parse_inline_formatting_image_inline_in_paragraph() {
        // An image embedded between text.
        let segments = parse_inline_formatting("Before ![pic](/img.png) after");
        assert_eq!(segments.len(), 3);
        assert!(matches!(segments[0], TextSegment::Plain("Before ")));
        assert!(matches!(
            segments[1],
            TextSegment::Image {
                alt: "pic",
                src: "/img.png"
            }
        ));
        assert!(matches!(segments[2], TextSegment::Plain(" after")));
    }

    #[test]
    fn test_parse_inline_formatting_image_not_mistaken_for_link() {
        // `![...]` must parse as an image, never as plain `!` + link.
        let segments = parse_inline_formatting("![alt](u)");
        assert_eq!(segments.len(), 1);
        assert!(matches!(segments[0], TextSegment::Image { .. }));
    }

    #[test]
    fn test_parse_inline_formatting_item_ref_not_mistaken_for_link() {
        // `[[WDO-42]]` must parse as an item ref, never as a `[text](url)` link.
        let segments = parse_inline_formatting("[[WDO-42]]");
        assert_eq!(segments.len(), 1);
        assert!(matches!(segments[0], TextSegment::ItemRef(42)));
    }

    #[test]
    fn test_parse_inline_formatting_lone_exclamation_is_plain() {
        // A bare `!` (not an image opener) stays plain text.
        let segments = parse_inline_formatting("Wow! Nice");
        assert_eq!(
            segments
                .iter()
                .filter(|s| matches!(s, TextSegment::Image { .. }))
                .count(),
            0,
            "no spurious image"
        );
        let joined: String = segments
            .iter()
            .map(|s| match s {
                TextSegment::Plain(p) => *p,
                _ => "",
            })
            .collect();
        assert_eq!(joined, "Wow! Nice");
    }

    #[test]
    fn test_parse_link_like_basic() {
        let parse = |text| parse_link_like(text, 0, &mut NextClose::default());
        assert_eq!(
            parse("[a](b)rest"),
            Some(("a", "b", 6)),
            "ends after the link span"
        );
        // Empty url → no match.
        assert_eq!(parse("[a]()"), None);
        // No paren after `]` → no match.
        assert_eq!(parse("[a] (b)"), None);
        // Not a link at all.
        assert_eq!(parse("plain"), None);
    }

    // =========================================================================
    // Extract Helper Tests
    // =========================================================================

    #[test]
    fn test_extract_ordered_list_text_basic() {
        assert_eq!(extract_ordered_list_text("1. First item"), "First item");
        assert_eq!(extract_ordered_list_text("2. Second item"), "Second item");
        assert_eq!(extract_ordered_list_text("10. Tenth item"), "Tenth item");
    }

    #[test]
    fn test_extract_ordered_list_text_preserves_content() {
        assert_eq!(
            extract_ordered_list_text("1. Item with **bold** text"),
            "Item with **bold** text"
        );
    }

    #[test]
    fn test_extract_ordered_list_text_no_number() {
        // When there's no number prefix, returns original text
        assert_eq!(
            extract_ordered_list_text("No number here"),
            "No number here"
        );
    }

    #[test]
    fn test_extract_task_item_unchecked() {
        let (text, checked) = extract_task_item("- [ ] Task to do");
        assert_eq!(text, "Task to do");
        assert!(!checked, "Unchecked task should return false");
    }

    #[test]
    fn test_extract_task_item_checked() {
        let (text, checked) = extract_task_item("- [x] Done task");
        assert_eq!(text, "Done task");
        assert!(checked, "Checked task should return true");

        // Also test uppercase X
        let (text2, checked2) = extract_task_item("- [X] Also done");
        assert_eq!(text2, "Also done");
        assert!(checked2, "Uppercase X should also be checked");
    }

    #[test]
    fn test_extract_task_item_no_checkbox() {
        // When there's no checkbox pattern, returns original text
        let (text, checked) = extract_task_item("Regular list item");
        assert_eq!(text, "Regular list item");
        assert!(!checked, "No checkbox should default to unchecked");
    }

    #[test]
    fn test_extract_task_item_preserves_formatting() {
        let (text, checked) = extract_task_item("- [x] Task with `code` and **bold**");
        assert_eq!(text, "Task with `code` and **bold**");
        assert!(checked);
    }

    // =========================================================================
    // write_markdown_to_fragment Tests (Production MCP code path)
    // =========================================================================

    #[test]
    fn test_write_markdown_fragment_heading() {
        let xml = write_markdown_to_fragment_xml("# Heading 1");
        assert_eq!(xml, "<heading level=\"1\">Heading 1</heading>");

        let xml = write_markdown_to_fragment_xml("## Heading 2");
        assert_eq!(xml, "<heading level=\"2\">Heading 2</heading>");

        let xml = write_markdown_to_fragment_xml("### Heading 3");
        assert_eq!(xml, "<heading level=\"3\">Heading 3</heading>");
    }

    #[test]
    fn test_write_markdown_fragment_heading_with_formatting() {
        let xml = write_markdown_to_fragment_xml("## **Important** heading");
        assert!(
            xml.contains("<heading level=\"2\">"),
            "Expected heading, got: {}",
            xml
        );
        assert!(
            xml.contains("<bold>Important</bold>"),
            "Expected bold, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_code_block() {
        let markdown = "```rust\nfn main() {\n    println!(\"Hello\");\n}\n```";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("<codeBlock language=\"rust\">"),
            "Expected codeBlock with language, got: {}",
            xml
        );
        assert!(
            xml.contains("fn main()"),
            "Expected code content, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_code_block_no_language() {
        let markdown = "```\nsome code\n```";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("<codeBlock>"),
            "Expected codeBlock without language attr, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_bullet_list() {
        let markdown = "- Item 1\n- Item 2\n- Item 3";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("<bulletList>"),
            "Expected bulletList, got: {}",
            xml
        );
        assert!(
            xml.contains("<listItem>"),
            "Expected listItem, got: {}",
            xml
        );
        assert!(
            xml.contains("<paragraph>Item 1</paragraph>"),
            "Expected Item 1, got: {}",
            xml
        );
        assert!(
            xml.contains("<paragraph>Item 2</paragraph>"),
            "Expected Item 2, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_bullet_list_with_formatting() {
        let xml = write_markdown_to_fragment_xml("- Item with **bold** text");
        assert!(
            xml.contains("<bold>bold</bold>"),
            "Expected bold in list item, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_ordered_list() {
        let markdown = "1. First\n2. Second\n3. Third";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("<orderedList start=\"1\">"),
            "Expected orderedList with start attr, got: {}",
            xml
        );
        assert!(
            xml.contains("<listItem>"),
            "Expected listItem, got: {}",
            xml
        );
        assert!(
            xml.contains("<paragraph>First</paragraph>"),
            "Expected First, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_task_list() {
        let markdown = "- [ ] Unchecked task\n- [x] Checked task";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("<taskList>"),
            "Expected taskList, got: {}",
            xml
        );
        assert!(
            xml.contains("<taskItem checked=\"false\">"),
            "Expected unchecked task, got: {}",
            xml
        );
        assert!(
            xml.contains("<taskItem checked=\"true\">"),
            "Expected checked task, got: {}",
            xml
        );
        assert!(
            xml.contains("Unchecked task"),
            "Expected task text, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_blockquote() {
        let markdown = "> This is a quote\n> Second line";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("<blockquote>"),
            "Expected blockquote, got: {}",
            xml
        );
        assert!(
            xml.contains("<paragraph>This is a quote</paragraph>"),
            "Expected quote text, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_blockquote_with_formatting() {
        let xml = write_markdown_to_fragment_xml("> Quote with *italic*");
        assert!(
            xml.contains("<italic>italic</italic>"),
            "Expected italic in blockquote, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_paragraph() {
        let xml = write_markdown_to_fragment_xml("Simple paragraph text");
        assert_eq!(xml, "<paragraph>Simple paragraph text</paragraph>");
    }

    #[test]
    fn test_write_markdown_fragment_inline_formatting() {
        let xml = write_markdown_to_fragment_xml("Text with **bold** and *italic* and `code`");
        assert!(
            xml.contains("<bold>bold</bold>"),
            "Expected bold, got: {}",
            xml
        );
        assert!(
            xml.contains("<italic>italic</italic>"),
            "Expected italic, got: {}",
            xml
        );
        assert!(
            xml.contains("<code>code</code>"),
            "Expected code, got: {}",
            xml
        );
    }

    // =========================================================================
    // Link & Image Tests — Production path (write_markdown_to_fragment_xml)
    // =========================================================================

    #[test]
    fn test_write_markdown_fragment_link() {
        // "Wodo" carries a `link` mark with href https://wodo.dev.
        let xml = write_markdown_to_fragment_xml("[Wodo](https://wodo.dev)");
        assert!(
            xml.contains("<link href=\"https://wodo.dev\">Wodo</link>"),
            "Expected link mark with href, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_link_inline() {
        // A link surrounded by other text in the same paragraph.
        let xml = write_markdown_to_fragment_xml("Visit [Wodo](https://wodo.dev) today");
        assert!(
            xml.contains("Visit "),
            "Expected leading text, got: {}",
            xml
        );
        assert!(
            xml.contains("<link href=\"https://wodo.dev\">Wodo</link>"),
            "Expected link mark, got: {}",
            xml
        );
        assert!(
            xml.contains(" today"),
            "Expected trailing text, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_image() {
        // An `image` element node with the src attribute.
        let xml = write_markdown_to_fragment_xml("![pic](/api/spaces/X/attachments/Y)");
        assert!(
            xml.contains("<image"),
            "Expected image element, got: {}",
            xml
        );
        assert!(
            xml.contains("src=\"/api/spaces/X/attachments/Y\""),
            "Expected image src, got: {}",
            xml
        );
        assert!(
            xml.contains("alt=\"pic\""),
            "Expected image alt, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_image_inline_in_paragraph() {
        // An image inline within a paragraph (text before + after).
        let xml = write_markdown_to_fragment_xml("Before ![pic](/img.png) after");
        assert!(
            xml.contains("<paragraph>"),
            "Expected paragraph, got: {}",
            xml
        );
        assert!(
            xml.contains("<image") && xml.contains("src=\"/img.png\""),
            "Expected inline image node, got: {}",
            xml
        );
        // Surrounding text preserved.
        assert!(
            xml.contains("Before ") && xml.contains(" after"),
            "Expected surrounding text, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_image_no_alt() {
        // Empty alt → no alt attribute emitted.
        let xml = write_markdown_to_fragment_xml("![](/img.png)");
        assert!(
            xml.contains("src=\"/img.png\""),
            "Expected image src, got: {}",
            xml
        );
        assert!(!xml.contains("alt="), "Expected no alt attr, got: {}", xml);
    }

    // =========================================================================
    // Table Tests — Production path (write_markdown_to_fragment_xml)
    // =========================================================================

    #[test]
    fn test_write_markdown_fragment_table_basic() {
        let markdown = "| Name | Age |\n| --- | --- |\n| Alice | 30 |\n| Bob | 25 |";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(xml.contains("<table>"), "Expected table, got: {}", xml);
        assert!(
            xml.contains("<tableHeader"),
            "Expected tableHeader, got: {}",
            xml
        );
        assert!(
            xml.contains("<tableCell"),
            "Expected tableCell, got: {}",
            xml
        );
        assert!(xml.contains("Alice"), "Expected Alice, got: {}", xml);
        assert!(xml.contains("Bob"), "Expected Bob, got: {}", xml);
        // No colspan/rowspan attributes — omitted so tiptap uses numeric defaults
        assert!(
            !xml.contains("colspan"),
            "Should NOT have colspan attr (yrs stores as string, breaks tiptap), got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_consecutive_tables() {
        let markdown = "| A | B |\n| --- | --- |\n| 1 | 2 |\n\n| X | Y |\n| --- | --- |\n| 3 | 4 |";
        let xml = write_markdown_to_fragment_xml(markdown);

        let table_count = xml.matches("<table>").count();
        assert_eq!(
            table_count, 2,
            "Expected 2 separate tables, got {}: {}",
            table_count, xml
        );
        assert!(
            xml.contains("<paragraph>1</paragraph>"),
            "First table cell, got: {}",
            xml
        );
        assert!(
            xml.contains("<paragraph>3</paragraph>"),
            "Second table cell, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_table_with_formatting() {
        let markdown = "| Feature | Status |\n| --- | --- |\n| **Tables** | `done` |";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("<bold>Tables</bold>"),
            "Expected bold, got: {}",
            xml
        );
        assert!(
            xml.contains("<code>done</code>"),
            "Expected code, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_table_header_only() {
        let markdown = "| Col A | Col B |\n| --- | --- |";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(xml.contains("<table>"), "Expected table, got: {}", xml);
        assert!(
            xml.contains("<tableHeader"),
            "Expected headers, got: {}",
            xml
        );
        assert!(
            !xml.contains("<tableCell"),
            "No data cells expected, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_table_padding() {
        let markdown = "| A | B | C |\n| --- | --- | --- |\n| x |";
        let xml = write_markdown_to_fragment_xml(markdown);

        let header_count = xml.matches("<tableHeader").count();
        let cell_count = xml.matches("<tableCell").count();
        assert_eq!(header_count, 3, "Expected 3 headers, got: {}", xml);
        assert_eq!(cell_count, 3, "Expected 3 cells (2 padded), got: {}", xml);
    }

    #[test]
    fn short_rows_of_wide_tables_add_few_cells() {
        let markdown = format!(
            "{}|\n{}|\n{}",
            "|a".repeat(500),
            "|-".repeat(500),
            "|b|\n".repeat(1000)
        );
        let xml = write_markdown_to_fragment_xml(&markdown);
        assert_eq!(xml.matches("<tableRow").count(), 1001);
        assert_eq!(xml.matches("<tableCell").count(), 1000 + MAX_TABLE_PADDING);
    }

    #[test]
    fn marks_after_an_embed_stay_in_place() {
        let nodes = inline_nodes("![alt](src) text **bold** more", None);
        let Node::Text(runs) = &nodes[0] else {
            panic!("text first, got {nodes:?}")
        };
        let runs: Vec<_> = runs
            .iter()
            .map(|(t, marks)| (t.as_str(), marks.len()))
            .collect();
        assert_eq!(runs, [(" text ", 0), ("bold", 1), (" more", 0)]);
        assert_eq!(nodes[1], image("src", "alt"));
    }

    /// Quadratic, any of these would take minutes
    #[test]
    fn hostile_text_is_written_quickly() {
        let started = std::time::Instant::now();
        for pattern in ["a\n\n", "- a\n", "[", "![", "[[", "[a](", "**a** b "] {
            let markdown = pattern.repeat(300_000 / pattern.len());
            write_markdown_to_fragment_xml(&markdown);
        }
        assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());
    }

    #[test]
    fn test_write_markdown_fragment_table_escaped_pipe() {
        let markdown = "| A | B |\n| --- | --- |\n| hello \\| world | ok |";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("hello | world"),
            "Expected unescaped pipe in cell, got: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_table_in_document() {
        let markdown = "# Report\n\nSome intro text.\n\n| Metric | Value |\n| --- | --- |\n| Speed | Fast |\n\nConclusion paragraph.";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("<heading level=\"1\">Report</heading>"),
            "Expected heading, got: {}",
            xml
        );
        assert!(
            xml.contains("<paragraph>Some intro text.</paragraph>"),
            "Expected intro, got: {}",
            xml
        );
        assert!(xml.contains("<table>"), "Expected table, got: {}", xml);
        assert!(
            xml.contains("<paragraph>Conclusion paragraph.</paragraph>"),
            "Expected conclusion, got: {}",
            xml
        );
    }

    // =========================================================================
    // Table helper unit tests
    // =========================================================================

    #[test]
    fn test_scan_table_separator_valid() {
        assert_eq!(scan_table_separator("| --- | --- |"), Some(2));
        assert_eq!(scan_table_separator("| :--- | ---: |"), Some(2));
        assert_eq!(scan_table_separator("| :---: | --- |"), Some(2));
        assert_eq!(scan_table_separator("--- | ---"), Some(2));
        assert_eq!(scan_table_separator("| - | - |"), Some(2));
        assert_eq!(scan_table_separator("| --- | --- | --- |"), Some(3));
    }

    #[test]
    fn test_scan_table_separator_invalid() {
        assert_eq!(scan_table_separator("| abc | def |"), None);
        assert_eq!(scan_table_separator("no pipes here"), None);
        assert_eq!(scan_table_separator("| | |"), None); // no dashes
        assert_eq!(scan_table_separator(""), None);
    }

    #[test]
    fn test_split_table_row_basic() {
        assert_eq!(split_table_row("| a | b | c |"), vec!["a", "b", "c"]);
        assert_eq!(split_table_row("a | b | c"), vec!["a", "b", "c"]);
        assert_eq!(split_table_row("| a | b"), vec!["a", "b"]);
    }

    #[test]
    fn test_split_table_row_escaped() {
        assert_eq!(split_table_row("| a \\| b | c |"), vec!["a | b", "c"]);
    }

    #[test]
    fn test_split_table_row_empty_cells() {
        assert_eq!(split_table_row("| | b |"), vec!["", "b"]);
        assert_eq!(split_table_row("| a | |"), vec!["a", ""]);
    }

    // =========================================================================
    // GFM soft wrap: joined paragraphs + list-item lazy continuations
    // =========================================================================

    #[test]
    fn test_soft_wrapped_lines_join_into_one_paragraph() {
        let markdown = "This space follows a bid from *\"should we even do this?\"* to handing the\nsigned work over to delivery.\n\nA second paragraph.";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert_eq!(
            xml.matches("<paragraph>").count(),
            2,
            "blank line separates paragraphs; soft-wrapped lines don't: {}",
            xml
        );
        assert!(
            xml.contains("to handing the signed work over to delivery."),
            "wrapped lines join with a single space: {}",
            xml
        );
    }

    #[test]
    fn test_inline_marks_span_soft_wrapped_lines() {
        let markdown = "It is built around one idea: **phases are\nguidance, not gates.**";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert!(
            xml.contains("<bold>phases are guidance, not gates.</bold>"),
            "bold spanning a source line break must resolve: {}",
            xml
        );
        assert!(!xml.contains("**"), "no literal markers left: {}", xml);
    }

    #[test]
    fn test_ordered_list_with_continuation_lines_stays_one_list() {
        let markdown = "1. **Bid decision** — qualify before you invest. The only deliverable is\n   an honest bid / no-bid call.\n2. **Proposal submitted** — usually the one date you don't control.\n   Everything funnels into it.\n3. **Contract signed** — clarifications and legal.\n4. **Delivery handover** — knowledge lands with delivery.";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert_eq!(
            xml.matches("<orderedList").count(),
            1,
            "continuation lines must not split the list: {}",
            xml
        );
        assert_eq!(xml.matches("<listItem>").count(), 4, "four items: {}", xml);
        assert!(
            xml.contains(
                "qualify before you invest. The only deliverable is an honest bid / no-bid call."
            ),
            "continuation joins into its item: {}",
            xml
        );
    }

    #[test]
    fn test_bullet_and_task_lists_with_continuation_lines() {
        let markdown = "- **Status** tracks the work: Todo, Doing, **Waiting** — parked on someone\n  else (the client, a partner, legal) — Done, Dropped.\n- Second bullet.\n\n- [ ] We can meet every mandatory requirement (or have a credible\n      waiver path)\n- [x] Done one.";
        let xml = write_markdown_to_fragment_xml(markdown);

        assert_eq!(
            xml.matches("<bulletList>").count(),
            1,
            "one bullet list: {}",
            xml
        );
        assert!(
            xml.contains("parked on someone else (the client, a partner, legal)"),
            "bullet continuation joins: {}",
            xml
        );
        assert_eq!(
            xml.matches("<taskList>").count(),
            1,
            "one task list: {}",
            xml
        );
        assert!(
            xml.contains("requirement (or have a credible waiver path)"),
            "task continuation joins: {}",
            xml
        );
    }

    #[test]
    fn test_write_markdown_fragment_comprehensive() {
        // Test all block types together - this is the pattern that failed in WDO-22
        let markdown = r#"# Heading 1

## Heading 2 with **bold**

Regular paragraph with `code` and *italic*.

- Bullet item 1
- Bullet item with **bold**

1. Ordered item 1
2. Ordered item 2

- [ ] Unchecked task
- [x] Checked task

```rust
fn main() {
    println!("Hello");
}
```

> Blockquote with *italic*

| Col A | Col B |
| --- | --- |
| val 1 | val 2 |"#;

        let xml = write_markdown_to_fragment_xml(markdown);

        // Verify all block types are present
        assert!(
            xml.contains("<heading level=\"1\">Heading 1</heading>"),
            "Expected heading 1, got: {}",
            xml
        );
        assert!(
            xml.contains("<heading level=\"2\">"),
            "Expected heading 2, got: {}",
            xml
        );
        assert!(
            xml.contains("<bulletList>"),
            "Expected bulletList, got: {}",
            xml
        );
        assert!(
            xml.contains("<orderedList"),
            "Expected orderedList, got: {}",
            xml
        );
        assert!(
            xml.contains("<taskList>"),
            "Expected taskList, got: {}",
            xml
        );
        assert!(
            xml.contains("<taskItem checked=\"false\">"),
            "Expected unchecked task, got: {}",
            xml
        );
        assert!(
            xml.contains("<taskItem checked=\"true\">"),
            "Expected checked task, got: {}",
            xml
        );
        assert!(
            xml.contains("<codeBlock"),
            "Expected codeBlock, got: {}",
            xml
        );
        assert!(
            xml.contains("<blockquote>"),
            "Expected blockquote, got: {}",
            xml
        );
        assert!(
            xml.contains("<code>code</code>"),
            "Expected inline code, got: {}",
            xml
        );
        assert!(
            xml.contains("<italic>italic</italic>"),
            "Expected italic, got: {}",
            xml
        );
        assert!(
            xml.contains("<bold>bold</bold>"),
            "Expected bold, got: {}",
            xml
        );
        assert!(xml.contains("<table>"), "Expected table, got: {}", xml);
        assert!(
            xml.contains("<tableHeader"),
            "Expected tableHeader, got: {}",
            xml
        );
        assert!(
            xml.contains("<paragraph>val 1</paragraph>"),
            "Expected table cell content, got: {}",
            xml
        );
    }

    // =========================================================================
    // write_markdown_to_fragment Tests (real-world documents)
    // =========================================================================

    #[test]
    fn test_write_markdown_fragment_research_document() {
        // Test the exact markdown pattern that exposed the WDO-22 bug
        let markdown = r#"## Research Findings

### Tools by Technology

**Rust (Cargo)**
- **cargo-about** - Generates license reports

```bash
cargo about init
```

> Note: This is recommended"#;

        let xml = write_markdown_to_fragment_xml(markdown);

        // Headings must NOT be rendered as paragraphs with literal markdown
        assert!(
            !xml.contains("<paragraph>## Research"),
            "Heading should not be in paragraph: {}",
            xml
        );
        assert!(
            xml.contains("<heading level=\"2\">Research Findings</heading>"),
            "Expected heading 2, got: {}",
            xml
        );
        assert!(
            xml.contains("<heading level=\"3\">Tools by Technology</heading>"),
            "Expected heading 3, got: {}",
            xml
        );
        assert!(
            xml.contains("<bold>Rust (Cargo)</bold>"),
            "Expected bold paragraph, got: {}",
            xml
        );
        assert!(
            xml.contains("<bulletList>"),
            "Expected bulletList, got: {}",
            xml
        );
        assert!(
            xml.contains("<codeBlock language=\"bash\">"),
            "Expected codeBlock, got: {}",
            xml
        );
        assert!(
            xml.contains("<blockquote>"),
            "Expected blockquote, got: {}",
            xml
        );
    }
}
