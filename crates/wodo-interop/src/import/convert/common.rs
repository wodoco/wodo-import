//! Helpers shared by the source-specific converters.

use base64::Engine as _;
use yrs::{Doc, ReadTxn, StateVector, Transact, WriteTxn};

use crate::markdown::write_markdown_to_fragment;
use crate::template::types::TemplateViewDef;

/// Encode markdown as the base64 Yjs rich-text blob the import builder expects
/// for `*_yjs` fields: a Yjs update whose root `XmlFragment` named `"content"`
/// holds the parsed Tiptap tree. Returns `None` for empty/whitespace input.
pub(crate) fn markdown_to_content_yjs(markdown: &str) -> Option<String> {
    if markdown.trim().is_empty() {
        return None;
    }
    let doc = Doc::new();
    {
        let mut txn = doc.transact_mut();
        let frag = txn.get_or_insert_xml_fragment("content");
        write_markdown_to_fragment(&mut txn, &frag, markdown, None);
    }
    let bytes = {
        let txn = doc.transact();
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    Some(base64::engine::general_purpose::STANDARD.encode(&bytes))
}

/// Lowercase a name into a URL-ish slug: ASCII alphanumerics kept, everything
/// else collapsed into single dashes. Empty results degrade to `"space"`.
pub(crate) fn slugify(name: &str) -> String {
    let mut slug = String::with_capacity(name.len());
    let mut last_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    let trimmed = slug.trim_end_matches('-').to_string();
    if trimmed.is_empty() {
        "space".to_string()
    } else {
        trimmed
    }
}

/// Guess a MIME type from a filename extension, for sources whose APIs don't
/// report one. Unknown extensions go `application/octet-stream`.
pub(crate) fn guess_content_type(filename: &str) -> String {
    let ext = filename
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "mp4" => "video/mp4",
        "mov" | "m4v" => "video/quicktime",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
    .to_string()
}

/// "YYYY-MM-DD" from an ISO datetime ("2026-07-20T17:00:00.000Z").
pub(crate) fn date_part(dt: &str) -> String {
    dt.split('T').next().unwrap_or(dt).to_string()
}

/// Whether a list/section name reads as a completion state, for sources whose
/// columns carry no status semantics ("Done", "Shipped", …, plus common
/// non-English equivalents).
pub(crate) fn is_completion_name(name: &str) -> bool {
    let n = name.trim().to_lowercase();
    [
        "done",
        "complete",
        "completed",
        "finished",
        "shipped",
        "released",
        "closed",
        "live",
        "deployed",
        "klaar",
        "fertig",
        "terminé",
        "termine",
    ]
    .iter()
    .any(|w| n == *w || n.starts_with(&format!("{w} ")) || n.ends_with(&format!(" {w}")))
}

/// A standard board-view definition for converter output: items grouped by
/// `column_grouping`, no filters, archived hidden.
pub(crate) fn board_view(
    id: &str,
    name: &str,
    column_grouping: &str,
    sort_order: &str,
) -> TemplateViewDef {
    TemplateViewDef {
        id: id.to_string(),
        name: name.to_string(),
        content_type: "items".to_string(),
        view_type: "board".to_string(),
        column_grouping: Some(column_grouping.to_string()),
        row_grouping: None,
        sort_order: sort_order.to_string(),
        show_archived: false,
        filters: None,
        zoom_level: None,
        table_columns: None,
    }
}
