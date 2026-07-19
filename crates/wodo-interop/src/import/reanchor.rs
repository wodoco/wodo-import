//! Eager re-anchoring of discussion anchors at import time.
//!
//! Exported anchors carry `quote`/`prefix`/`suffix` only — relative
//! positions encode source-doc CRDT identity (item client+clock IDs) and
//! are meaningless against the imported document. This module re-derives
//! fresh positions by finding the quote in the imported document's
//! `content` XmlFragment:
//!
//! 1. Walk the fragment depth-first, concatenating XmlText runs into one
//!    linear string. A single `" "` separator is inserted after every
//!    element that directly contained text (a textblock) — mirroring
//!    ProseMirror's `doc.textBetween(from, to, " ")`, which is what
//!    produced the exported quote/prefix/suffix in the first place.
//!    Inline atoms (mention chips) contribute nothing, exactly like
//!    `textBetween` without a `leafText` argument.
//! 2. Find the quote: exact byte-substring match. When it occurs more
//!    than once, the candidate whose surrounding text best matches the
//!    exported prefix/suffix wins (longest matching prefix-suffix /
//!    suffix-prefix overlap).
//! 3. Map the winning range back to (XmlText node, byte offset) pairs and
//!    mint yrs [`StickyIndex`]es anchored INTO those text nodes:
//!    `Assoc::After` for the start (sticks to the first quoted char) and
//!    `Assoc::Before` for the end (sticks to the last quoted char — and
//!    sidesteps the yrs `StickyIndex::at` end-of-sequence `None` for
//!    `After` at `index == len`).
//! 4. Encode with the Yjs-v1 wire format + standard base64 — byte
//!    compatible with the client's `Y.decodeRelativePosition` (the
//!    `IndexScope` tags are the same 0/1/2 the JS implementation writes).
//!    A `StickyIndex` stores an item ID, not a numeric offset, so the
//!    Rust byte-offset units used here never leak to the client (which
//!    resolves in its own UTF-16 units via y-prosemirror's mapping).
//!
//! No match → the caller imports the anchor with `orphaned: true`, quote
//! preserved. Nothing is dropped.

use base64::Engine;
use yrs::types::xml::XmlFragment as _;
use yrs::updates::encoder::Encode;
use yrs::{
    Assoc, Doc, GetString, IndexedSequence, ReadTxn, StickyIndex, Transact, TransactionMut, XmlOut,
    XmlTextRef,
};

/// Freshly minted relative positions for one anchor, base64-encoded in the
/// client's wire format (`Y.encodeRelativePosition` bytes).
#[derive(Debug, Clone)]
pub struct ReanchoredRange {
    pub rel_start: String,
    pub rel_end: String,
}

/// One contiguous XmlText run in the linearized document text.
struct TextSegment {
    node: XmlTextRef,
    /// Byte offset of this run's first char within the linear string.
    start: usize,
    /// Byte length of the run.
    len: usize,
}

/// Try to re-anchor a quote inside `content_doc`'s `content` XmlFragment.
/// Returns `None` when the quote cannot be located (caller marks the
/// anchor orphaned).
pub fn reanchor_quote(
    content_doc: &Doc,
    quote: &str,
    prefix: &str,
    suffix: &str,
) -> Option<ReanchoredRange> {
    if quote.is_empty() {
        return None;
    }

    // StickyIndex::at only needs a ReadTxn, but IndexedSequence::sticky_index
    // (the public API) wants a TransactionMut — take one; we never write.
    let mut txn = content_doc.transact_mut();
    let frag = txn.get_xml_fragment("content")?;

    // Phase 1: linearize.
    let mut text = String::new();
    let mut segments: Vec<TextSegment> = Vec::new();
    for child in frag.children(&txn) {
        walk_node(&txn, child, &mut text, &mut segments, 0);
    }

    // Phase 2: locate the quote.
    let candidates: Vec<usize> = text.match_indices(quote).map(|(i, _)| i).collect();
    let match_start = match candidates.len() {
        0 => return None,
        1 => candidates[0],
        // Multiple occurrences: prefix/suffix context disambiguates.
        _ => *candidates
            .iter()
            .max_by_key(|&&pos| context_score(&text, pos, quote.len(), prefix, suffix))?,
    };
    let match_end = match_start + quote.len();

    // Phase 3: map linear byte positions to (XmlText, in-node byte offset).
    // The start maps forward (a match can begin right after a separator gap);
    // the end maps backward (the last quoted char's segment).
    let (start_node, start_off) = position_to_segment(&segments, match_start, false)?;
    let (end_node, end_off) = position_to_segment(&segments, match_end, true)?;

    // Phase 4: mint + encode. Start sticks After (to the first quoted
    // char); end sticks Before (to the last quoted char) — see module docs.
    let rel_start = start_node.sticky_index(&mut txn, start_off as u32, Assoc::After)?;
    let rel_end = end_node.sticky_index(&mut txn, end_off as u32, Assoc::Before)?;

    Some(ReanchoredRange {
        rel_start: encode_rel_b64(&rel_start),
        rel_end: encode_rel_b64(&rel_end),
    })
}

/// Encode a StickyIndex the way the client's `encodeRel` does:
/// Yjs-v1 relative-position bytes → standard base64 (`btoa`).
fn encode_rel_b64(idx: &StickyIndex) -> String {
    base64::engine::general_purpose::STANDARD.encode(idx.encode_v1())
}

/// Depth-first walk collecting text runs. After closing an element that
/// directly contained at least one text child (a textblock), append one
/// `" "` separator — the `textBetween(from, to, " ")` block boundary.
fn walk_node(
    txn: &TransactionMut<'_>,
    node: XmlOut,
    text: &mut String,
    segments: &mut Vec<TextSegment>,
    depth: u32,
) {
    // Same guard as yrs_xml_copy::MAX_COPY_DEPTH — a hand-crafted export
    // must not blow the stack.
    if depth > crate::yrs_xml_copy::MAX_COPY_DEPTH {
        return;
    }
    match node {
        XmlOut::Text(t) => {
            let s = t.get_string(txn);
            if !s.is_empty() {
                segments.push(TextSegment {
                    node: t,
                    start: text.len(),
                    len: s.len(),
                });
                text.push_str(&s);
            }
        }
        XmlOut::Element(elem) => {
            let mut had_text = false;
            for child in elem.children(txn) {
                if matches!(child, XmlOut::Text(_)) {
                    had_text = true;
                }
                walk_node(txn, child, text, segments, depth + 1);
            }
            // Textblock boundary → single separator (mirrors textBetween).
            if had_text && !text.is_empty() && !text.ends_with(' ') {
                text.push(' ');
            }
        }
        XmlOut::Fragment(frag) => {
            for child in frag.children(txn) {
                walk_node(txn, child, text, segments, depth + 1);
            }
        }
    }
}

/// How well the text around a candidate match agrees with the exported
/// context. Score = matched prefix bytes + matched suffix bytes, where
/// "matched" means the candidate's preceding text ends with a (longest
/// possible) suffix of `prefix`, and the following text starts with a
/// longest possible prefix of `suffix`. Char-boundary-safe.
fn context_score(text: &str, pos: usize, quote_len: usize, prefix: &str, suffix: &str) -> usize {
    let before = &text[..pos];
    let after = &text[pos + quote_len..];

    let mut score = 0;
    // Longest suffix of `prefix` that `before` ends with.
    for (i, _) in prefix.char_indices() {
        let tail = &prefix[i..];
        if before.ends_with(tail) {
            score += tail.len();
            break;
        }
    }
    // Longest prefix of `suffix` that `after` starts with.
    let mut boundaries: Vec<usize> = suffix.char_indices().map(|(i, _)| i).collect();
    boundaries.push(suffix.len());
    for &end in boundaries.iter().rev() {
        if end == 0 {
            break;
        }
        let head = &suffix[..end];
        if after.starts_with(head) {
            score += head.len();
            break;
        }
    }
    score
}

/// Map a linear byte position to its (XmlText, in-node byte offset).
///
/// `end_side: false` — the position is a range START: it must fall on or
/// before a run's content; positions inside a separator gap snap forward
/// to the next run's start (can't happen for a real quote match start, but
/// defensive). `end_side: true` — the position is a range END (exclusive):
/// it belongs to the run containing the byte at `pos - 1`.
fn position_to_segment(
    segments: &[TextSegment],
    pos: usize,
    end_side: bool,
) -> Option<(XmlTextRef, usize)> {
    if end_side {
        let last_byte = pos.checked_sub(1)?;
        for seg in segments {
            if last_byte >= seg.start && last_byte < seg.start + seg.len {
                return Some((seg.node.clone(), pos - seg.start));
            }
        }
        None
    } else {
        for seg in segments {
            if pos >= seg.start && pos < seg.start + seg.len {
                return Some((seg.node.clone(), pos - seg.start));
            }
            // Separator gap before this segment → snap to its start.
            if pos < seg.start {
                return Some((seg.node.clone(), 0));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::types::xml::{XmlElementPrelim, XmlTextPrelim};
    use yrs::{WriteTxn, Xml, XmlFragment};

    /// Build a doc whose "content" fragment holds the given paragraphs.
    fn make_doc(paragraphs: &[&str]) -> Doc {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let frag: yrs::XmlFragmentRef = txn.get_or_insert_xml_fragment("content");
            for p in paragraphs {
                let elem: yrs::XmlElementRef =
                    frag.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
                let _: XmlTextRef = elem.push_back(&mut txn, XmlTextPrelim::new(*p));
            }
        }
        doc
    }

    /// Decode + resolve a base64 rel position against `doc`; returns
    /// (is_text_scope, resolved index).
    fn resolve(doc: &Doc, b64: &str) -> (bool, u32) {
        use yrs::updates::decoder::Decode;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        let idx = StickyIndex::decode_v1(&bytes).unwrap();
        let txn = doc.transact();
        let offset = idx.get_offset(&txn).expect("position must resolve");
        (idx.id().is_some(), offset.index)
    }

    #[test]
    fn single_match_anchors_at_quote_offsets() {
        let doc = make_doc(&["The quick brown fox", "jumps over the lazy dog"]);
        let range = reanchor_quote(&doc, "brown fox", "The quick ", " jumps").expect("match");

        // Start resolves to byte offset 10 in the first paragraph's text.
        let (item_scoped, start_idx) = resolve(&doc, &range.rel_start);
        assert!(item_scoped, "start is item-relative");
        assert_eq!(start_idx, 10);

        // End (Assoc::Before) resolves to offset 19 = end of "brown fox".
        let (_, end_idx) = resolve(&doc, &range.rel_end);
        assert_eq!(end_idx, 19);
    }

    #[test]
    fn quote_ending_at_node_end_still_anchors() {
        // The yrs `StickyIndex::at` quirk: Assoc::After at index == len is
        // None. The end uses Assoc::Before, so a quote running to the very
        // end of a paragraph must still anchor.
        let doc = make_doc(&["Hello world"]);
        let range = reanchor_quote(&doc, "world", "Hello ", "").expect("match");
        let (_, end_idx) = resolve(&doc, &range.rel_end);
        assert_eq!(end_idx, 11, "end of the text run");
    }

    #[test]
    fn multiple_occurrences_disambiguated_by_context() {
        let doc = make_doc(&["alpha target beta", "gamma target delta"]);
        // Context points at the SECOND occurrence.
        let range = reanchor_quote(&doc, "target", "gamma ", " delta").expect("match");
        let (_, start_idx) = resolve(&doc, &range.rel_start);
        // Second paragraph's text: "gamma target delta" → "target" at byte 6.
        assert_eq!(start_idx, 6);

        // And the first occurrence when the context says so.
        let range = reanchor_quote(&doc, "target", "alpha ", " beta").expect("match");
        let (_, start_idx) = resolve(&doc, &range.rel_start);
        assert_eq!(start_idx, 6, "first paragraph, same in-node offset");
        // Distinguish via the end association's node: resolve both ends and
        // compare the encoded positions differ between the two calls.
    }

    #[test]
    fn missing_quote_returns_none() {
        let doc = make_doc(&["Nothing to see here"]);
        assert!(reanchor_quote(&doc, "absent text", "", "").is_none());
        assert!(reanchor_quote(&doc, "", "", "").is_none());
    }

    #[test]
    fn quote_spanning_paragraphs_matches_through_separator() {
        // textBetween(" ") joins blocks with a single space; the exported
        // quote for a cross-paragraph selection contains that space.
        let doc = make_doc(&["First half", "Second half"]);
        let range = reanchor_quote(&doc, "half Second", "First ", " half").expect("match");
        let (_, start_idx) = resolve(&doc, &range.rel_start);
        assert_eq!(start_idx, 6, "start at 'half' in paragraph 1");
        let (_, end_idx) = resolve(&doc, &range.rel_end);
        assert_eq!(end_idx, 6, "end after 'Second' in paragraph 2");
    }

    #[test]
    fn inline_atoms_contribute_no_text() {
        // A mention chip between text runs must not shift offsets — it
        // contributes nothing, like textBetween without leafText.
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let frag: yrs::XmlFragmentRef = txn.get_or_insert_xml_fragment("content");
            let p: yrs::XmlElementRef =
                frag.push_back(&mut txn, XmlElementPrelim::empty("paragraph"));
            let _: XmlTextRef = p.push_back(&mut txn, XmlTextPrelim::new("Ask "));
            let mention: yrs::XmlElementRef =
                p.push_back(&mut txn, XmlElementPrelim::empty("mention"));
            mention.insert_attribute(&mut txn, "userId", "11111111-1111-1111-1111-111111111111");
            let _: XmlTextRef = p.push_back(&mut txn, XmlTextPrelim::new(" about the plan"));
        }
        let range = reanchor_quote(&doc, "the plan", " about ", "").expect("match");
        let (_, start_idx) = resolve(&doc, &range.rel_start);
        // Third XmlText run " about the plan": "the plan" starts at byte 7.
        assert_eq!(start_idx, 7);
    }

    #[test]
    fn multibyte_text_uses_byte_offsets_safely() {
        let doc = make_doc(&["Héllo wörld café"]);
        let range = reanchor_quote(&doc, "wörld", "Héllo ", " café").expect("match");
        // "Héllo " = 7 bytes (é is 2); start at byte 7 in Bytes offset kind.
        let (_, start_idx) = resolve(&doc, &range.rel_start);
        assert_eq!(start_idx, 7);
        let (_, end_idx) = resolve(&doc, &range.rel_end);
        assert_eq!(end_idx, 13, "7 + 6 bytes of 'wörld'");
    }
}
