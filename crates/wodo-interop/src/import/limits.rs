//! What an import may hold in memory, shared by the import that enforces it and
//! the exports that warn about it.
//!
//! Bytes alone don't bound memory. A JSON value takes as little as two bytes
//! in the file and a Yjs block as little as four, and both take dozens to
//! hundreds once parsed, so their numbers are capped as well.

use base64::Engine;

use crate::export::types::SpaceExport;

/// Cap on data.json, decompressed
pub const MAX_DATA_JSON_BYTES: u64 = 128 * 1024 * 1024;

/// Cap on the number of JSON values in data.json
pub const MAX_DATA_JSON_VALUES: usize = 2_000_000;

/// Cap on the Yjs blocks and values of all rich text together
pub const MAX_YJS_ELEMENTS: usize = 2_000_000;

/// The reason to refuse a data.json over [`MAX_DATA_JSON_BYTES`]
pub fn too_many_bytes() -> String {
    format!(
        "data.json is larger than {} MB",
        MAX_DATA_JSON_BYTES / (1024 * 1024)
    )
}

/// Check data.json before parsing it.
pub fn check_data_json(json: &[u8]) -> Result<(), String> {
    if json.len() as u64 > MAX_DATA_JSON_BYTES {
        return Err(too_many_bytes());
    }
    if count_values(json) > MAX_DATA_JSON_VALUES {
        return Err(format!(
            "data.json holds more than {MAX_DATA_JSON_VALUES} values"
        ));
    }
    Ok(())
}

/// Check the rich text of a parsed export before building documents from it.
/// Text that doesn't decode counts for nothing: the build leaves it out.
pub fn check_rich_text(export: &SpaceExport) -> Result<(), String> {
    let mut elements = 0;
    for base64 in rich_text(export) {
        elements += base64::engine::general_purpose::STANDARD
            .decode(base64)
            .ok()
            .and_then(|bytes| yjs_guard::count_elements(&bytes).ok())
            .unwrap_or(0);
        if elements > MAX_YJS_ELEMENTS {
            return Err(format!(
                "the rich text holds more than {MAX_YJS_ELEMENTS} elements"
            ));
        }
    }
    Ok(())
}

/// Every base64 Yjs update in an export
fn rich_text(export: &SpaceExport) -> impl Iterator<Item = &str> {
    let items = export.items.iter().flat_map(|item| {
        [&item.description_yjs, &item.completion_note_yjs]
            .into_iter()
            .chain(item.comments.iter().map(|comment| &comment.content_yjs))
    });
    let documents = export.documents.iter().flat_map(|doc| {
        let messages = doc.discussions.iter().flat_map(|d| &d.messages);
        std::iter::once(&doc.content_yjs).chain(messages.map(|message| &message.content_yjs))
    });
    std::iter::once(&export.overview_yjs)
        .chain(items)
        .chain(documents)
        .filter_map(|text| text.as_deref())
}

/// Upper bound on the number of values in a JSON text: every value but the
/// first follows a `[`, `:` or `,` outside a string.
pub(crate) fn count_values(json: &[u8]) -> usize {
    let mut values = 1;
    let mut in_string = false;
    let mut bytes = json.iter();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => in_string = !in_string,
            b'\\' if in_string => {
                bytes.next();
            }
            b'[' | b':' | b',' if !in_string => values += 1,
            _ => {}
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_counted_outside_strings() {
        assert_eq!(count_values(br#""a,b:[c""#), 1);
        assert_eq!(count_values(br#""quote \" , [ \\""#), 1);
        // Six values; the comma before "b" counts as well
        assert_eq!(count_values(br#"{"a":[1,"x,y",null],"b":2}"#), 7);
    }

    #[test]
    fn many_small_values_are_refused() {
        let json = format!("[{}0]", "0,".repeat(MAX_DATA_JSON_VALUES));
        assert!(check_data_json(json.as_bytes()).is_err());
        assert!(check_data_json(b"[0,0,0]").is_ok());
    }

    #[test]
    fn rich_text_is_counted_across_the_export() {
        // One client, one block with half the allowed values (null), no deletes
        let mut update = vec![1, 1, 1, 0, 8, 1, 1, b'a'];
        let mut count = MAX_YJS_ELEMENTS / 2;
        while count >= 128 {
            update.push(count as u8 | 128);
            count >>= 7;
        }
        update.push(count as u8);
        update.extend(std::iter::repeat_n(126, MAX_YJS_ELEMENTS / 2));
        update.push(0);
        let text = base64::engine::general_purpose::STANDARD.encode(update);

        let mut export: SpaceExport = serde_json::from_value(serde_json::json!({
            "format": "wodo-space-export-v2", "exported_at": "2026-06-11T00:00:00Z",
            "space": {
                "id": "66666666-6666-6666-6666-666666666666", "name": "Demo", "slug": "demo",
                "region": "eu", "short_id_visible": true, "created_at": "2026-01-01T00:00:00Z"
            },
            "labels": {"order": [], "primary_label_id": null, "definitions": {}},
            "milestones": {"order": [], "definitions": {}}, "cycles": [],
            "views": {"order": [], "definitions": {}}, "items": [], "documents": [],
            "attachments": [], "users": [], "teams": []
        }))
        .unwrap();
        export.overview_yjs = Some(text.clone());
        assert!(check_rich_text(&export).is_ok());
        export.documents = vec![crate::export::types::ExportDocument {
            content_yjs: Some(text),
            ..Default::default()
        }];
        assert!(check_rich_text(&export).is_err());
    }
}
