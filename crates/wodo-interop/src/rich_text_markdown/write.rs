//! Markdown plus tags → a TipTap fragment, for MCP writes (WDO-237): the
//! inverse of the reader (`super`).
//!
//! Parsed with pulldown-cmark (CommonMark with GFM tables, strikethrough and
//! task lists), so backslash escapes, entities, nested lists, list start
//! numbers, code fences of any length, `---` and hard breaks read as
//! markdown does. The editor's custom nodes are written as the reader's
//! tags (`INLINE_TAGS`, `BLOCK_TAGS`), at their position, with their
//! attributes: quoted values are strings, unquoted ones booleans or
//! numbers. In a table cell, which is one line, `<br>` is a hard break and
//! `<br><br>` starts a new paragraph. Any other tag or HTML stays literal
//! text, as does the old `[[WDO-42]]` reference.
//!
//! The editor's tags are swapped for placeholder characters before markdown
//! parsing (`hide_tags`), so markdown never reads them as HTML: a line
//! starting with one would open an HTML block, and the lines after it would
//! stay unparsed. Where a placeholder lands in text it becomes its node; in
//! code, a link target or alt text it is the tag's source again.
//!
//! The written nodes fit the editor's schema: a container that needs a
//! block (a table cell, a list item, a blockquote) gets an empty paragraph,
//! and a list that is a task list has task items only.
//!
//! An item embed takes `itemId="…"` or `item="WDO-42"` (resolved against the
//! space's short ids), exactly one. Everything is parsed before anything is
//! written: a tag that doesn't resolve fails the whole write.

use std::collections::HashMap;
use std::sync::Arc;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use uuid::Uuid;
use yrs::branch::{Branch, BranchPtr};
use yrs::types::{Attrs, Delta};
use yrs::{
    Any, In, Map, Text, TransactionMut, XmlElementPrelim, XmlFragment, XmlOut, XmlTextPrelim,
    XmlTextRef,
};

/// Resolves a short id (`WDO-42`) to the item's UUID
pub type ItemResolver<'a> = &'a dyn Fn(&str) -> Option<Uuid>;

/// The editor's custom nodes that sit in text
const INLINE_TAGS: &[&str] = &["itemEmbed", "docEmbed", "mention", "wodoWidget"];

/// The editor's custom nodes that are blocks of their own
const BLOCK_TAGS: &[&str] = &["image", "linkPreview"];

/// The deepest the open blocks may nest. Writing and dropping the nodes
/// recurses per level, so unbounded nesting (`> > > …`) would overflow the
/// stack. The reader writes at most 64 levels, a list level taking two.
const MAX_NESTING: usize = 256;

/// A node to write: an element with typed attributes, or text runs with
/// their marks
#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    Element {
        tag: String,
        attrs: Vec<(String, Any)>,
        children: Vec<Node>,
    },
    Text(Vec<(String, Attrs)>),
}

/// Parses `markdown` into the nodes to write; an error names every tag that
/// can't be written
pub fn parse_markdown(
    markdown: &str,
    resolver: Option<ItemResolver<'_>>,
) -> Result<Vec<Node>, String> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let (hidden, pieces) = hide_tags(markdown)?;
    let mut builder = Builder::new(resolver, pieces);
    let mut in_empty_task = false;
    for (event, range) in Parser::new_ext(&hidden, options).into_offset_iter() {
        // An item that is only its marker: GFM reads no task marker without
        // text after it, so its `[ ]` would stay text
        if in_empty_task && !matches!(event, Event::End(TagEnd::Item)) {
            continue;
        }
        in_empty_task = false;
        let empty_task = match event {
            Event::Start(Tag::Item) => empty_task_item(&hidden[range]),
            _ => None,
        };
        builder.event(event);
        if let Some(checked) = empty_task {
            builder.task_marker(checked);
            in_empty_task = true;
        }
        if builder.stack.len() > MAX_NESTING {
            return Err(format!("content nests more than {MAX_NESTING} levels deep"));
        }
    }
    builder.finish()
}

/// `Some(checked)` for a list item's source that is only a marker and a
/// task box, `- [ ]` or `1. [x]`; an escaped `\[ \]` is text
fn empty_task_item(source: &str) -> Option<bool> {
    let source = source.trim();
    let rest = match source.strip_prefix(['-', '*', '+']) {
        Some(rest) => rest,
        None => source
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .strip_prefix(['.', ')'])?,
    };
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    match rest.trim_start() {
        "[ ]" => Some(false),
        "[x]" | "[X]" => Some(true),
        _ => None,
    }
}

/// Replaces the fragment's content with `nodes`, keeping the fragment an
/// editor may be bound to
pub fn replace_fragment<P: XmlFragment>(txn: &mut TransactionMut, frag: &P, nodes: &[Node]) {
    let len = frag.len(txn);
    if len > 0 {
        frag.remove_range(txn, 0, len);
    }
    write_nodes(txn, frag, nodes);
}

/// Adds `nodes` after the fragment's content, which stays as it is (its
/// blocks keep their identity). A trailing empty paragraph, the editor's
/// usual last line, stays last: the nodes go before it, so they don't
/// follow a blank line, and text a user is typing into it isn't lost
pub fn append_fragment<P: XmlFragment>(txn: &mut TransactionMut, frag: &P, nodes: &[Node]) {
    let len = frag.len(txn);
    let empty_last = match len.checked_sub(1).and_then(|at| frag.get(txn, at)) {
        Some(yrs::XmlOut::Element(last)) => {
            last.tag().as_ref() == "paragraph"
                && last
                    .children(txn)
                    .all(|child| matches!(child, yrs::XmlOut::Text(text) if text.len(txn) == 0))
        }
        _ => false,
    };
    insert_nodes(txn, frag, if empty_last { len - 1 } else { len }, nodes);
}

/// Appends `nodes` to `parent`
pub fn write_nodes<P: XmlFragment>(txn: &mut TransactionMut, parent: &P, nodes: &[Node]) {
    insert_nodes(txn, parent, parent.len(txn), nodes);
}

/// Inserts `nodes` into `parent`, the first at index `at`
pub fn insert_nodes<P: XmlFragment>(txn: &mut TransactionMut, parent: &P, at: u32, nodes: &[Node]) {
    let inserts = nodes.iter().map(Splice::Insert);
    let splices: Vec<Splice> = std::iter::once(Splice::Keep(at)).chain(inserts).collect();
    splice_nodes(txn, parent, &splices);
}

/// A step of `splice_nodes` through the children of a node
#[derive(Debug, Clone, Copy)]
pub enum Splice<'a> {
    Keep(u32),
    Delete(u32),
    Insert(&'a Node),
}

/// Edits the children of `parent`, going through them once; those after the
/// last step stay.
///
/// yrs walks to the index on every insert and removal, so doing them one by
/// one takes time quadratic in their number. A delta walks there once and goes
/// on from there. yrs only offers it on text, which is the same list of items
/// underneath.
pub fn splice_nodes<P: XmlFragment>(txn: &mut TransactionMut, parent: &P, splices: &[Splice]) {
    if !splices.iter().any(|s| !matches!(s, Splice::Keep(_))) {
        return;
    }
    let mut delta: Vec<Delta<In>> = Vec::new();
    for splice in splices {
        match (splice, delta.last_mut()) {
            (Splice::Keep(0) | Splice::Delete(0), _) => {}
            (Splice::Keep(n), Some(Delta::Retain(kept, _))) => *kept += n,
            // Each deletion walks the rest of the list
            (Splice::Delete(n), Some(Delta::Deleted(deleted))) => *deleted += n,
            (Splice::Keep(n), _) => delta.push(Delta::Retain(*n, None)),
            (Splice::Delete(n), _) => delta.push(Delta::Deleted(*n)),
            (Splice::Insert(node), _) => {
                let empty: In = match node {
                    Node::Element { tag, .. } => XmlElementPrelim::empty(tag.as_str()).into(),
                    Node::Text(_) => XmlTextPrelim::new("").into(),
                };
                delta.push(Delta::Inserted(empty, None));
            }
        }
    }
    let branch: &Branch = parent.as_ref();
    XmlTextRef::from(BranchPtr::from(branch)).apply_delta(txn, delta);

    // The inserted children, still empty
    let mut inserted = Vec::new();
    let mut children = parent.children(txn);
    for splice in splices {
        match splice {
            Splice::Keep(0) | Splice::Delete(_) => {}
            Splice::Keep(n) => {
                children.nth(*n as usize - 1);
            }
            Splice::Insert(node) => inserted.extend(children.next().map(|child| (*node, child))),
        }
    }
    for (node, child) in inserted {
        match (node, child) {
            (
                Node::Element {
                    attrs, children, ..
                },
                XmlOut::Element(elem),
            ) => {
                // Through the attribute map: values keep their type
                let attr_map = super::attr_map(&elem);
                for (name, value) in attrs {
                    attr_map.insert(txn, name.as_str(), value.clone());
                }
                insert_nodes(txn, &elem, 0, children);
            }
            (Node::Text(runs), XmlOut::Text(text)) => {
                let runs = runs.iter().filter(|(chunk, _)| !chunk.is_empty());
                let delta = runs.map(|(chunk, attrs)| {
                    Delta::Inserted(chunk.as_str(), Some(Box::new(attrs.clone())))
                });
                text.apply_delta(txn, delta);
            }
            (node, child) => unreachable!("wrote {node:?}, found {child:?}"),
        }
    }
}

// =============================================================================
// Building nodes from markdown events
// =============================================================================

struct Frame {
    tag: String,
    attrs: Vec<(String, Any)>,
    children: Vec<Node>,
    /// A paragraph opened for loose text (a tight list item, a table cell,
    /// a tag): closed when a block starts or its container ends
    implicit: bool,
    /// A table row in the table head: its cells are headers
    header: bool,
    /// The rest of a paragraph or heading a block split: dropped when empty,
    /// its leading spaces dropped
    split: bool,
}

impl Frame {
    fn new(tag: &str, attrs: Vec<(String, Any)>) -> Self {
        Frame {
            tag: tag.to_string(),
            attrs,
            children: Vec::new(),
            implicit: false,
            header: false,
            split: false,
        }
    }
}

#[derive(Clone, PartialEq)]
enum Mark {
    Bold,
    Italic,
    Strike,
    Link(String),
}

/// What a placeholder stands for (`hide_tags`)
enum Piece {
    /// One of the editor's tags, and its source
    Tag {
        name: String,
        attrs: Vec<(String, Any)>,
        source: String,
    },
    /// A private-use character that was in the text already
    Literal(char),
}

struct ImageText {
    src: String,
    title: String,
    alt: String,
}

struct Builder<'r> {
    /// The open containers; the first is the fragment
    stack: Vec<Frame>,
    marks: Vec<Mark>,
    /// The text of the open code block
    code: Option<String>,
    /// The open image, collecting its alt text
    image: Option<ImageText>,
    errors: Vec<String>,
    resolver: Option<ItemResolver<'r>>,
    pieces: Vec<Piece>,
}

fn is_textblock(tag: &str) -> bool {
    tag == "paragraph" || tag == "heading"
}

impl<'r> Builder<'r> {
    fn new(resolver: Option<ItemResolver<'r>>, pieces: Vec<Piece>) -> Self {
        Builder {
            stack: vec![Frame::new("", Vec::new())],
            marks: Vec::new(),
            code: None,
            image: None,
            errors: Vec::new(),
            resolver,
            pieces,
        }
    }

    /// The piece a character stands for, if it is a placeholder
    fn piece(&self, c: char) -> Option<&Piece> {
        let index = (c as u32).checked_sub(FIRST_PLACEHOLDER)?;
        self.pieces.get(index as usize)
    }

    /// `text` with each placeholder its source again
    fn restore(&self, text: &str) -> String {
        if !text.chars().any(|c| self.piece(c).is_some()) {
            return text.to_string();
        }
        let mut restored = String::with_capacity(text.len());
        for c in text.chars() {
            match self.piece(c) {
                Some(Piece::Tag { source, .. }) => restored.push_str(source),
                Some(Piece::Literal(literal)) => restored.push(*literal),
                None => restored.push(c),
            }
        }
        restored
    }

    /// Text in which each placeholder becomes its tag's node
    fn text_with_tags(&mut self, text: &str) {
        let mut start = 0;
        for (at, c) in text.char_indices() {
            let Some(piece) = self.piece(c) else {
                continue;
            };
            let node = match piece {
                Piece::Tag { name, attrs, .. } => Ok((name.clone(), attrs.clone())),
                Piece::Literal(literal) => Err(*literal),
            };
            self.text(&text[start..at], false);
            match node {
                Ok((name, attrs)) => self.tag(&name, attrs),
                Err(literal) => self.text(&literal.to_string(), false),
            }
            start = at + c.len_utf8();
        }
        self.text(&text[start..], false);
    }

    fn finish(mut self) -> Result<Vec<Node>, String> {
        while self.stack.len() > 1 {
            self.pop();
        }
        if !self.errors.is_empty() {
            return Err(self.errors.join("; "));
        }
        Ok(self
            .stack
            .pop()
            .map(|root| root.children)
            .unwrap_or_default())
    }

    fn top(&mut self) -> &mut Frame {
        self.stack.last_mut().expect("the root frame")
    }

    /// Opens a block: an open loose-text paragraph ends first
    fn push(&mut self, frame: Frame) {
        self.close_implicit();
        self.stack.push(frame);
    }

    /// Closes the top frame into its parent. An empty paragraph is dropped;
    /// an empty container that needs a block gets an empty paragraph, and
    /// the items of a task list are task items.
    fn pop(&mut self) {
        if self.stack.len() < 2 {
            return;
        }
        let mut frame = self.stack.pop().expect("a frame");
        if (frame.tag == "paragraph" || frame.split) && frame.children.is_empty() {
            return;
        }
        if NEEDS_A_BLOCK.contains(&frame.tag.as_str()) && frame.children.is_empty() {
            frame.children.push(element("paragraph", Vec::new()));
        }
        if frame.tag == "taskList" {
            for child in &mut frame.children {
                if let Node::Element { tag, attrs, .. } = child {
                    if tag == "listItem" {
                        *tag = "taskItem".into();
                        *attrs = vec![("checked".into(), Any::Bool(false))];
                    }
                }
            }
        }
        let node = Node::Element {
            tag: frame.tag,
            attrs: frame.attrs,
            children: frame.children,
        };
        self.attach(node);
    }

    /// Adds a block to the top frame. A list item starts with a paragraph,
    /// so one comes first when the item's first block is something else.
    fn attach(&mut self, node: Node) {
        let top = self.top();
        let is_paragraph = matches!(&node, Node::Element { tag, .. } if tag == "paragraph");
        if (top.tag == "listItem" || top.tag == "taskItem")
            && top.children.is_empty()
            && !is_paragraph
        {
            top.children.push(element("paragraph", Vec::new()));
        }
        top.children.push(node);
    }

    fn close_implicit(&mut self) {
        if self.stack.last().is_some_and(|f| f.implicit) {
            self.pop();
        }
    }

    /// The paragraph or heading text goes into, opening a loose-text
    /// paragraph where there is none
    fn ensure_textblock(&mut self) {
        if !is_textblock(&self.top().tag) {
            let mut frame = Frame::new("paragraph", Vec::new());
            frame.implicit = true;
            self.stack.push(frame);
        }
    }

    fn text(&mut self, chunk: &str, code: bool) {
        if chunk.is_empty() {
            return;
        }
        self.ensure_textblock();
        let top = self.top();
        let chunk = if top.split && top.children.is_empty() {
            chunk.trim_start()
        } else {
            chunk
        };
        if chunk.is_empty() {
            return;
        }
        let mut attrs = Attrs::new();
        for mark in &self.marks {
            let (name, value) = match mark {
                Mark::Bold => ("bold", Any::Bool(true)),
                Mark::Italic => ("italic", Any::Bool(true)),
                Mark::Strike => ("strike", Any::Bool(true)),
                Mark::Link(href) => {
                    let link =
                        HashMap::from([("href".to_string(), Any::String(href.as_str().into()))]);
                    ("link", Any::Map(Arc::new(link)))
                }
            };
            attrs.insert(name.into(), value);
        }
        if code {
            attrs.insert("code".into(), Any::Bool(true));
        }
        let top = self.top();
        match top.children.last_mut() {
            Some(Node::Text(runs)) => match runs.last_mut() {
                Some((last, last_attrs)) if *last_attrs == attrs => last.push_str(chunk),
                _ => runs.push((chunk.to_string(), attrs)),
            },
            _ => top
                .children
                .push(Node::Text(vec![(chunk.to_string(), attrs)])),
        }
    }

    /// A node in text, where it stands
    fn inline_node(&mut self, node: Node) {
        self.ensure_textblock();
        self.top().children.push(node);
    }

    /// A node that is a block: it splits the paragraph it stands in, and the
    /// text after it continues in a paragraph of the same kind
    fn block_node(&mut self, node: Node) {
        if !is_textblock(&self.top().tag) {
            self.attach(node);
            return;
        }
        let rest = self.split_textblock();
        self.attach(node);
        self.stack.push(rest);
    }

    /// `<br>` in a table cell, which is one line: a hard break, and two in a
    /// row a new paragraph
    fn cell_break(&mut self) {
        let top = self.top();
        let after_a_break = is_textblock(&top.tag)
            && matches!(top.children.last(), Some(Node::Element { tag, .. }) if tag == "hardBreak");
        if !after_a_break {
            self.inline_node(element("hardBreak", Vec::new()));
            return;
        }
        top.children.pop();
        let rest = self.split_textblock();
        self.stack.push(rest);
    }

    /// Closes the open paragraph or heading, and returns the frame the text
    /// after the split continues in, of the same kind. The spaces at the
    /// split are dropped, and so is a side left empty.
    fn split_textblock(&mut self) -> Frame {
        let top = self.top();
        let mut rest = Frame::new(&top.tag.clone(), top.attrs.clone());
        rest.implicit = top.implicit;
        rest.split = true;
        if let Some(Node::Text(runs)) = top.children.last_mut() {
            if let Some((last, _)) = runs.last_mut() {
                last.truncate(last.trim_end().len());
            }
            runs.retain(|(chunk, _)| !chunk.is_empty());
            if runs.is_empty() {
                top.children.pop();
            }
        }
        if top.children.is_empty() {
            self.stack.pop();
        } else {
            self.pop();
        }
        rest
    }

    /// Whether a table cell is open; GFM tables don't nest
    fn in_cell(&self) -> bool {
        self.stack
            .iter()
            .any(|f| f.tag == "tableCell" || f.tag == "tableHeader")
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                if let Some(code) = &mut self.code {
                    code.push_str(&text);
                } else if let Some(image) = &mut self.image {
                    image.alt.push_str(&text);
                } else {
                    self.text_with_tags(&text);
                }
            }
            // Code is literal in markdown: the reader's entities are decoded here
            Event::Code(code) => {
                let code = decode_entities(&code);
                match &mut self.image {
                    Some(image) => image.alt.push_str(&code),
                    None => self.text(&self.restore(&code), true),
                }
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                if let Some(image) = &mut self.image {
                    image.alt.push_str(&html);
                } else if is_line_break(&html) && self.in_cell() {
                    self.cell_break();
                } else {
                    self.literal(&html);
                }
            }
            Event::SoftBreak | Event::HardBreak if self.image.is_some() => {
                if let Some(image) = &mut self.image {
                    image.alt.push(' ');
                }
            }
            Event::SoftBreak => self.text(" ", false),
            Event::HardBreak => self.inline_node(element("hardBreak", Vec::new())),
            Event::Rule => {
                self.close_implicit();
                self.attach(element("horizontalRule", Vec::new()));
            }
            Event::TaskListMarker(checked) => self.task_marker(checked),
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.push(Frame::new("paragraph", Vec::new())),
            Tag::Heading { level, .. } => {
                let level = Any::Number(level as u8 as f64);
                self.push(Frame::new("heading", vec![("level".into(), level)]));
            }
            Tag::BlockQuote(_) => self.push(Frame::new("blockquote", Vec::new())),
            Tag::CodeBlock(kind) => {
                let attrs = match kind {
                    CodeBlockKind::Fenced(language) if !language.trim().is_empty() => {
                        let language = self.restore(language.trim());
                        vec![("language".into(), Any::String(language.into()))]
                    }
                    _ => Vec::new(),
                };
                self.push(Frame::new("codeBlock", attrs));
                self.code = Some(String::new());
            }
            Tag::List(Some(start)) => {
                let start = Any::Number(start as f64);
                self.push(Frame::new("orderedList", vec![("start".into(), start)]));
            }
            Tag::List(None) => self.push(Frame::new("bulletList", Vec::new())),
            Tag::Item => self.push(Frame::new("listItem", Vec::new())),
            Tag::Table(_) => self.push(Frame::new("table", Vec::new())),
            Tag::TableHead => {
                let mut row = Frame::new("tableRow", Vec::new());
                row.header = true;
                self.push(row);
            }
            Tag::TableRow => self.push(Frame::new("tableRow", Vec::new())),
            Tag::TableCell => {
                let header = self.top().header;
                self.push(Frame::new(
                    if header { "tableHeader" } else { "tableCell" },
                    Vec::new(),
                ));
            }
            Tag::Emphasis => self.marks.push(Mark::Italic),
            Tag::Strong => self.marks.push(Mark::Bold),
            Tag::Strikethrough => self.marks.push(Mark::Strike),
            Tag::Link { dest_url, .. } => {
                let href = self.restore(&dest_url);
                self.marks.push(Mark::Link(href));
            }
            Tag::Image {
                dest_url, title, ..
            } => {
                self.image = Some(ImageText {
                    src: dest_url.to_string(),
                    title: title.to_string(),
                    alt: String::new(),
                })
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph
            | TagEnd::Heading(_)
            | TagEnd::BlockQuote(_)
            | TagEnd::List(_)
            | TagEnd::Item
            | TagEnd::Table
            | TagEnd::TableHead
            | TagEnd::TableRow
            | TagEnd::TableCell => {
                // Loose text of a container ends with it
                if !matches!(tag, TagEnd::Paragraph | TagEnd::Heading(_)) {
                    self.close_implicit();
                }
                self.pop();
            }
            TagEnd::CodeBlock => {
                let code = self.code.take().unwrap_or_default();
                let code = decode_entities(code.strip_suffix('\n').unwrap_or(&code));
                let code = self.restore(&code);
                if !code.is_empty() {
                    self.top()
                        .children
                        .push(Node::Text(vec![(code, Attrs::new())]));
                }
                self.pop();
            }
            TagEnd::HtmlBlock => self.close_implicit(),
            TagEnd::Emphasis => self.pop_mark(|m| *m == Mark::Italic),
            TagEnd::Strong => self.pop_mark(|m| *m == Mark::Bold),
            TagEnd::Strikethrough => self.pop_mark(|m| *m == Mark::Strike),
            TagEnd::Link => self.pop_mark(|m| matches!(m, Mark::Link(_))),
            TagEnd::Image => {
                if let Some(image) = self.image.take() {
                    let src = self.restore(&image.src);
                    let mut attrs = vec![("src".to_string(), Any::String(src.into()))];
                    for (name, value) in [("alt", image.alt), ("title", image.title)] {
                        let value = self.restore(&value);
                        if !value.is_empty() {
                            attrs.push((name.into(), Any::String(value.into())));
                        }
                    }
                    self.block_node(element("image", attrs));
                }
            }
            _ => {}
        }
    }

    fn pop_mark(&mut self, is: impl Fn(&Mark) -> bool) {
        if let Some(at) = self.marks.iter().rposition(is) {
            self.marks.remove(at);
        }
    }

    /// A task list's marker: the item and its list become a task item and
    /// list
    fn task_marker(&mut self, checked: bool) {
        let Some(at) = self.stack.iter().rposition(|f| f.tag == "listItem") else {
            return;
        };
        self.stack[at].tag = "taskItem".into();
        self.stack[at].attrs = vec![("checked".into(), Any::Bool(checked))];
        if at > 0 {
            self.stack[at - 1].tag = "taskList".into();
            self.stack[at - 1].attrs.clear();
        }
    }

    /// Raw HTML, which isn't one of the editor's tags: text, in which a
    /// placeholder is still its tag's node. A block's line ends add nothing.
    fn literal(&mut self, text: &str) {
        let in_text = is_textblock(&self.top().tag);
        if !in_text && text.trim().is_empty() {
            return;
        }
        let text = if in_text {
            text.to_string()
        } else {
            text.trim_end().to_string()
        };
        self.text_with_tags(&decode_entities(&text));
    }

    /// The tag's node; an attribute given twice is an error (which one
    /// would count is ambiguous)
    fn tag(&mut self, tag: &str, attrs: Vec<(String, Any)>) {
        if let Some((name, _)) = attrs
            .iter()
            .enumerate()
            .find_map(|(i, (name, _))| attrs[..i].iter().find(|(n, _)| n == name))
        {
            self.errors.push(format!("<{tag}/> repeats {name}"));
            return;
        }
        let attrs = match tag {
            "itemEmbed" => match self.item_embed(attrs) {
                Ok(attrs) => attrs,
                Err(e) => {
                    self.errors.push(e);
                    return;
                }
            },
            _ => attrs,
        };
        let node = element(tag, attrs);
        if BLOCK_TAGS.contains(&tag) {
            self.block_node(node);
        } else {
            self.inline_node(node);
        }
    }

    /// `itemId="…"` as given, or `item="WDO-42"` resolved; exactly one
    fn item_embed(&self, attrs: Vec<(String, Any)>) -> Result<Vec<(String, Any)>, String> {
        let get = |name: &str| {
            attrs
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        let others = attrs
            .iter()
            .filter(|(n, _)| n != "itemId" && n != "item")
            .cloned();
        match (get("itemId"), get("item")) {
            (Some(_), Some(_)) => Err("<itemEmbed/> takes itemId or item, not both".into()),
            (None, None) => Err("<itemEmbed/> needs itemId=\"…\" or item=\"WDO-42\"".into()),
            (Some(_), None) => Ok(attrs.clone()),
            (None, Some(item)) => {
                let short_id = match &item {
                    Any::String(s) => s.trim().to_string(),
                    other => other.to_string(),
                };
                let uuid = self.resolver.and_then(|resolve| resolve(&short_id));
                match uuid {
                    Some(uuid) => {
                        let mut kept =
                            vec![("itemId".to_string(), Any::String(uuid.to_string().into()))];
                        kept.extend(others);
                        Ok(kept)
                    }
                    None => Err(format!(
                        "<itemEmbed item=\"{short_id}\"/>: no item {short_id} in this space"
                    )),
                }
            }
        }
    }
}

/// `<br>`, `<br/>` or `<br />`, in any case
fn is_line_break(html: &str) -> bool {
    html.trim()
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .is_some_and(|name| {
            name.trim_end_matches('/')
                .trim_end()
                .eq_ignore_ascii_case("br")
        })
}

fn element(tag: &str, attrs: Vec<(String, Any)>) -> Node {
    Node::Element {
        tag: tag.to_string(),
        attrs,
        children: Vec::new(),
    }
}

/// Containers whose content must hold a block
const NEEDS_A_BLOCK: &[&str] = &[
    "listItem",
    "taskItem",
    "blockquote",
    "tableCell",
    "tableHeader",
];

/// The first placeholder: Unicode's private use plane 15
const FIRST_PLACEHOLDER: u32 = 0xF0000;
const LAST_PLACEHOLDER: u32 = 0xFFFFD;

/// `markdown` with each of the editor's tags (not after a backslash), and
/// each private-use plane 15 character already in it, swapped for a
/// placeholder: the character `FIRST_PLACEHOLDER` + its index in the pieces
fn hide_tags(markdown: &str) -> Result<(String, Vec<Piece>), String> {
    let mut hidden = String::with_capacity(markdown.len());
    let mut pieces = Vec::new();
    let mut rest = markdown;
    while let Some(c) = rest.chars().next() {
        let piece = match c {
            '<' if !escaped(&markdown[..markdown.len() - rest.len()]) => {
                parse_tag(rest).map(|(name, attrs, len)| {
                    let source = rest[..len].to_string();
                    (
                        Piece::Tag {
                            name,
                            attrs,
                            source,
                        },
                        len,
                    )
                })
            }
            c if (FIRST_PLACEHOLDER..=LAST_PLACEHOLDER).contains(&(c as u32)) => {
                Some((Piece::Literal(c), c.len_utf8()))
            }
            _ => None,
        };
        match piece {
            Some((piece, len)) => {
                let placeholder = char::from_u32(FIRST_PLACEHOLDER + pieces.len() as u32)
                    .filter(|p| (*p as u32) <= LAST_PLACEHOLDER)
                    .ok_or_else(|| "too many tags".to_string())?;
                hidden.push(placeholder);
                pieces.push(piece);
                rest = &rest[len..];
            }
            None => {
                hidden.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    Ok((hidden, pieces))
}

/// Whether the text ends in a backslash that escapes what follows
fn escaped(before: &str) -> bool {
    before.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1
}

/// A tag, its attributes and the length it takes
type ParsedTag = (String, Vec<(String, Any)>, usize);

/// `<tag a="…" b=false/>` (or `<tag …>` with an optional `</tag>`) at the
/// start of `html`, for the editor's tags only: the tag, its attributes and
/// the length it takes
fn parse_tag(html: &str) -> Option<ParsedTag> {
    let bytes = html.as_bytes();
    let mut at = 1;
    let name_end = html[at..]
        .find(|c: char| !c.is_ascii_alphanumeric())
        .map(|n| at + n)
        .unwrap_or(html.len());
    let name = &html[at..name_end];
    if !INLINE_TAGS.contains(&name) && !BLOCK_TAGS.contains(&name) {
        return None;
    }
    at = name_end;
    let mut attrs = Vec::new();
    loop {
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        if html[at..].starts_with("/>") {
            at += 2;
            break;
        }
        if html[at..].starts_with('>') {
            at += 1;
            let close = format!("</{name}>");
            if html[at..].starts_with(&close) {
                at += close.len();
            }
            break;
        }
        // An attribute: name, then a quoted or unquoted value
        let attr_end = html[at..]
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .map(|n| at + n)?;
        if attr_end == at || bytes.get(attr_end) != Some(&b'=') {
            return None;
        }
        let attr = &html[at..attr_end];
        at = attr_end + 1;
        let value = match bytes.get(at)? {
            quote @ (b'"' | b'\'') => {
                let end = html[at + 1..].find(*quote as char)? + at + 1;
                let value = Any::String(decode_entities(&html[at + 1..end]).into());
                at = end + 1;
                value
            }
            _ => {
                let end = html[at..]
                    .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                    .map(|n| at + n)?;
                let raw = &html[at..end];
                at = end;
                match raw {
                    "true" => Any::Bool(true),
                    "false" => Any::Bool(false),
                    _ => match raw.parse::<f64>() {
                        Ok(n) => Any::Number(n),
                        Err(_) => Any::String(raw.into()),
                    },
                }
            }
        };
        attrs.push((attr.to_string(), value));
    }
    Some((name.to_string(), attrs, at))
}

/// The entities the reader writes; `&amp;` last
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::super::fragment_to_markdown;
    use super::*;
    use yrs::{
        Doc, GetString, ReadTxn, Transact, WriteTxn, Xml, XmlElementPrelim, XmlElementRef,
        XmlFragment, XmlTextPrelim,
    };

    /// Writes `markdown` into a fresh document: its XML, and its markdown
    /// as the reader gives it back
    fn write(
        markdown: &str,
        resolver: Option<ItemResolver<'_>>,
    ) -> Result<(String, String), String> {
        let nodes = parse_markdown(markdown, resolver)?;
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let frag = txn.get_or_insert_xml_fragment("content");
            replace_fragment(&mut txn, &frag, &nodes);
        }
        let txn = doc.transact();
        let frag = txn.get_xml_fragment("content").expect("content");
        Ok((frag.get_string(&txn), fragment_to_markdown(&txn, &frag)))
    }

    fn xml(markdown: &str) -> String {
        write(markdown, None).expect("written").0
    }

    /// Long content is written in linear time: quadratic, this would take
    /// minutes
    #[test]
    fn long_content_is_written_quickly() {
        let started = std::time::Instant::now();
        for markdown in [
            "a\n\n".repeat(100_000),
            "- a\n".repeat(100_000),
            "**a** b ".repeat(50_000),
        ] {
            let nodes = parse_markdown(&markdown, None).unwrap();
            let doc = Doc::new();
            let mut txn = doc.transact_mut();
            let frag = txn.get_or_insert_xml_fragment("content");
            replace_fragment(&mut txn, &frag, &nodes);
            append_fragment(&mut txn, &frag, &nodes);
        }
        assert!(started.elapsed().as_secs() < 30, "{:?}", started.elapsed());
    }

    #[test]
    fn tags_are_nodes_where_they_stand() {
        // Attribute order in the XML isn't fixed: compare without the mention's
        let written =
            xml("See <itemEmbed itemId=\"a\"/> and <mention label=\"Al\" userId=\"u\"/>.");
        let (start, rest) = written.split_once("<mention ").expect("a mention");
        let (mention_attrs, end) = rest.split_once('>').expect("its end");
        assert_eq!(
            start,
            "<paragraph>See <itemEmbed itemId=\"a\"></itemEmbed> and "
        );
        assert!(mention_attrs.contains("label=\"Al\"") && mention_attrs.contains("userId=\"u\""));
        assert_eq!(end, "</mention>.</paragraph>");
        // Alone on its line: in a paragraph, not an HTML block
        assert_eq!(
            xml("<wodoWidget config=\"{&quot;v&quot;:1}\"/>"),
            "<paragraph><wodoWidget config=\"{\"v\":1}\"></wodoWidget></paragraph>"
        );
        // A block tag is a block
        let (_, read) = write(
            "Before\n\n<image alt=\"c\" src=\"/s.png\" width=75/>\n\nAfter",
            None,
        )
        .unwrap();
        assert_eq!(
            read,
            "Before\n\n<image alt=\"c\" src=\"/s.png\" width=75/>\n\nAfter"
        );
    }

    #[test]
    fn unquoted_values_keep_their_type() {
        let doc = Doc::new();
        let nodes = parse_markdown(
            "<linkPreview href=\"https://x.dev\" loading=false error=false/>",
            None,
        )
        .unwrap();
        let Node::Element { attrs, .. } = &nodes[0] else {
            panic!("an element")
        };
        assert_eq!(
            attrs,
            &vec![
                ("href".to_string(), Any::String("https://x.dev".into())),
                ("loading".to_string(), Any::Bool(false)),
                ("error".to_string(), Any::Bool(false)),
            ]
        );
        drop(doc);
    }

    #[test]
    fn an_item_embed_takes_an_id_or_a_short_id() {
        let id = Uuid::new_v4();
        let resolver = move |short_id: &str| (short_id == "WDO-42").then_some(id);
        let (written, _) = write("See <itemEmbed item=\"WDO-42\"/>", Some(&resolver)).unwrap();
        assert!(written.contains(&format!("itemId=\"{id}\"")), "{written}");
        assert!(!written.contains("item=\""), "{written}");

        let err = |md: &str| write(md, Some(&resolver)).unwrap_err();
        assert!(err("<itemEmbed item=\"WDO-43\"/>").contains("no item WDO-43"));
        assert!(err("<itemEmbed itemId=\"a\" item=\"WDO-42\"/>").contains("not both"));
        assert!(err("<itemEmbed/>").contains("needs itemId"));
        // No resolver (no space to look in): the short id doesn't resolve
        assert!(write("<itemEmbed item=\"WDO-42\"/>", None).is_err());
    }

    #[test]
    fn a_line_starting_with_a_tag_is_markdown() {
        // No line end after the tag, in a list or before more text
        assert_eq!(
            xml("- <itemEmbed itemId=\"a\"/>\n- <itemEmbed itemId=\"b\"/>"),
            "<bulletList><listItem><paragraph><itemEmbed itemId=\"a\"></itemEmbed></paragraph></listItem>\
             <listItem><paragraph><itemEmbed itemId=\"b\"></itemEmbed></paragraph></listItem></bulletList>"
        );
        assert_eq!(
            xml("<itemEmbed itemId=\"a\"/>\nsaid **hi**"),
            "<paragraph><itemEmbed itemId=\"a\"></itemEmbed> said <bold>hi</bold></paragraph>"
        );
    }

    #[test]
    fn tags_in_code_and_after_a_backslash_stay_text() {
        assert_eq!(
            xml("`<itemEmbed itemId=\"a\"/>` and \\<itemEmbed itemId=\"b\"/>\n\n```\n<itemEmbed itemId=\"c\"/>\n```"),
            "<paragraph><code><itemEmbed itemId=\"a\"/></code> and <itemEmbed itemId=\"b\"/></paragraph>\
             <codeBlock><itemEmbed itemId=\"c\"/></codeBlock>"
        );
        // A private-use character in the text is itself
        assert_eq!(xml("A \u{F0000} b"), "<paragraph>A \u{F0000} b</paragraph>");
    }

    #[test]
    fn a_repeated_attribute_is_an_error() {
        let err = write("<mention userId=\"a\" label=\"A\" userId=\"b\"/>", None).unwrap_err();
        assert_eq!(err, "<mention/> repeats userId");
    }

    #[test]
    fn an_item_that_is_only_a_task_box_is_an_empty_task_item() {
        assert_eq!(
            xml("- [ ]"),
            "<taskList><taskItem checked=\"false\"><paragraph></paragraph></taskItem></taskList>"
        );
        assert_eq!(
            xml("1. [x]\n2. [ ] Two"),
            "<taskList><taskItem checked=\"true\"><paragraph></paragraph></taskItem>\
             <taskItem checked=\"false\"><paragraph>Two</paragraph></taskItem></taskList>"
        );
        // The reader's escaped text stays text
        assert_eq!(
            xml("- \\[ \\]"),
            "<bulletList><listItem><paragraph>[ ]</paragraph></listItem></bulletList>"
        );
    }

    #[test]
    fn a_task_list_has_task_items_only() {
        for markdown in ["- [x] Done\n- Plain", "- Plain\n- [x] Done"] {
            let written = xml(markdown);
            assert!(!written.contains("<listItem>"), "{written}");
            assert!(
                written.contains("<taskItem checked=\"false\"><paragraph>Plain"),
                "{written}"
            );
        }
    }

    #[test]
    fn containers_that_need_a_block_get_a_paragraph() {
        assert_eq!(
            xml("| A | B |\n| --- | --- |\n| 1 |  |"),
            "<table><tableRow><tableHeader><paragraph>A</paragraph></tableHeader><tableHeader><paragraph>B</paragraph></tableHeader></tableRow>\
             <tableRow><tableCell><paragraph>1</paragraph></tableCell><tableCell><paragraph></paragraph></tableCell></tableRow></table>"
        );
        assert_eq!(
            xml("-\n\n> "),
            "<bulletList><listItem><paragraph></paragraph></listItem></bulletList><blockquote><paragraph></paragraph></blockquote>"
        );
    }

    #[test]
    fn a_br_in_a_cell_is_a_hard_break_and_two_a_new_paragraph() {
        assert_eq!(
            xml("| A |\n| --- |\n| one<br>two <br/><br /> three<BR>four |"),
            "<table><tableRow><tableHeader><paragraph>A</paragraph></tableHeader></tableRow>\
             <tableRow><tableCell><paragraph>one<hardBreak></hardBreak>two</paragraph>\
             <paragraph>three<hardBreak></hardBreak>four</paragraph></tableCell></tableRow></table>"
        );
        // Outside a cell a line can end with `\`: <br> stays text
        assert_eq!(xml("one<br>two"), "<paragraph>one<br>two</paragraph>");
    }

    /// What the reader gives back: attribute order in the XML isn't fixed
    fn read(markdown: &str) -> String {
        write(markdown, None).expect("written").1
    }

    #[test]
    fn an_image_in_a_heading_leaves_no_empty_heading() {
        assert_eq!(
            read("## Logo ![l](/l.png)"),
            "## Logo\n\n<image alt=\"l\" src=\"/l.png\"/>"
        );
        assert_eq!(
            read("# ![l](/l.png) Title"),
            "<image alt=\"l\" src=\"/l.png\"/>\n\n# Title"
        );
    }

    #[test]
    fn an_images_alt_text_keeps_its_code() {
        assert_eq!(
            read("![run `npm i` first](/x.png)"),
            "<image alt=\"run npm i first\" src=\"/x.png\"/>"
        );
    }

    #[test]
    fn other_tags_and_short_id_brackets_stay_text() {
        assert_eq!(
            xml("A <b>bold</b> tag and [[WDO-42]]"),
            "<paragraph>A &lt;b&gt;bold&lt;/b&gt; tag and [[WDO-42]]</paragraph>"
                .replace("&lt;", "<")
                .replace("&gt;", ">")
        );
    }

    #[test]
    fn lists_nest_and_keep_their_start() {
        let written = xml("5. Five\n   - Bullet\n6. Six\n\n- [x] Done\n- [ ] Open");
        assert!(written.starts_with("<orderedList start=\"5\"><listItem><paragraph>Five</paragraph><bulletList><listItem><paragraph>Bullet</paragraph></listItem></bulletList></listItem>"), "{written}");
        assert!(written.contains("<taskList><taskItem checked=\"true\"><paragraph>Done</paragraph></taskItem><taskItem checked=\"false\">"), "{written}");
    }

    #[test]
    fn an_image_in_text_becomes_a_block() {
        let (_, read) = write("See ![chart](/c.png) here", None).unwrap();
        assert_eq!(read, "See\n\n<image alt=\"chart\" src=\"/c.png\"/>\n\nhere");
    }

    #[test]
    fn escapes_and_entities_decode() {
        assert_eq!(
            xml("\\# not a heading \\*x\\* R&amp;D &lt;b>\n\n`` a`b `` and\n\n```\nVec&lt;T>\n```"),
            "<paragraph># not a heading *x* R&D <b></paragraph><paragraph><code>a`b</code> and</paragraph><codeBlock>Vec<T></codeBlock>"
        );
    }

    /// Everything the reader writes reads back the same after a write
    #[test]
    fn deep_nesting_is_refused_not_a_stack_overflow() {
        for unit in ["> ", "- ", "1. "] {
            let err = parse_markdown(&format!("{}x", unit.repeat(100_000)), None).unwrap_err();
            assert!(err.contains("levels deep"), "{err}");
        }
        // What the reader writes at its deepest still writes
        let nested = (0..64)
            .map(|i| format!("{}- x", "  ".repeat(i)))
            .collect::<Vec<_>>();
        assert!(parse_markdown(&nested.join("\n"), None).is_ok());
    }

    #[test]
    fn a_heading_ending_in_a_hash_keeps_it() {
        for heading in ["Issue #", "Two ##", "#", "C#"] {
            let doc = Doc::new();
            {
                let mut txn = doc.transact_mut();
                let frag = txn.get_or_insert_xml_fragment("content");
                let h: XmlElementRef = frag.insert(&mut txn, 0, XmlElementPrelim::empty("heading"));
                h.insert_attribute(&mut txn, "level", "2");
                h.insert(&mut txn, 0, XmlTextPrelim::new(heading));
            }
            let read = {
                let txn = doc.transact();
                fragment_to_markdown(&txn, &txn.get_xml_fragment("content").unwrap())
            };
            assert_eq!(
                xml(&read),
                format!("<heading level=\"2\">{heading}</heading>"),
                "{read}"
            );
        }
    }

    #[test]
    fn what_the_reader_writes_writes_back_the_same() {
        let markdown = "## Plan for *Q3*\n\n\
            Intro with **bold**, ~~strike~~, `code`, [a link](https://wodo.dev/?a=1&amp;b=2) and \
            <itemEmbed itemId=\"5fa7de52-66a4-4ccc-947e-e48741cf18ea\"/> inline\\\n\
            next line\n\n\
            \\# not a heading, \\*\\*not bold\\*\\*, 2024. a year, R&amp;D, a &lt;tag\n\n\
            2024\\. A year at a line start\n\n\
            > Quoted\n>\n> Twice\n\n\
            5. Five\n   - Nested\n6. Six\n\n   More about six\n\n\
            - [x] Done\n- [ ] Open\n\n\
            ````rust\nlet s = \"```\";\n````\n\n\
            ---\n\n\
            | Name | Note |\n| --- | --- |\n| A | x \\| y |\n| B<br>b2 | One<br><br>Two |\n\n\
            <image alt=\"chart\" src=\"/api/spaces/s/attachments/a\" width=75/>\n\n\
            <linkPreview error=false href=\"https://wodo.dev\" loading=false/>\n\n\
            <wodoWidget config=\"{&quot;v&quot;:1,&quot;title&quot;:&quot;A &amp; &lt;B&gt;&quot;}\"/>";
        let (_, first) = write(markdown, None).unwrap();
        assert_eq!(first, markdown);
        let (_, second) = write(&first, None).unwrap();
        assert_eq!(second, first);
    }
}
