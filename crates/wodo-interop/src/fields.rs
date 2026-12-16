//! Custom fields: definitions in a space's `config`, values on its items.
//!
//! ```text
//! config.fields_order: Y.Array<field_id>
//! config.fields: Y.Map<field_id, Y.Map {
//!     id, name, description: String | null,
//!     kind: "text" | "number" | "date",
//!     decimals: Number (number fields, 0..10),
//!     applies_when: Y.Map { label_id, value_ids: Y.Array } (absent = always),
//!     deprecated, deprecated_at, deprecated_by }>
//! items.{item_id}.field:{field_id}: String | Number   (absent = empty)
//! ```
//!
//! Labels hold categories; fields hold values. A field applies to an item
//! always, or when one label has one of a set of values; a value whose field
//! stops applying is kept, hidden. Validate on write, tolerate on read: any
//! writer can store anything, so readers never drop a value that doesn't fit.
//!
//! The Wodo web client applies the same parse and validity rules; one table
//! of cases, run against both, keeps them in step.

use std::collections::{HashMap, HashSet};

use yrs::{Any, Array, ArrayPrelim, Map, MapPrelim, MapRef, Out, ReadTxn, TransactionMut};

/// A space has at most this many fields that are not deprecated
pub const MAX_ACTIVE_FIELDS: usize = 25;
/// A number field shows at most this many decimals
pub const MAX_DECIMALS: u8 = 10;
/// The longest text value, in Unicode code points
pub const MAX_TEXT_CHARS: usize = 500;
/// The most significant digits a number keeps, so it survives an f64 exactly
pub const MAX_SIGNIFICANT_DIGITS: usize = 15;

/// The longest field name, in Unicode code points
pub const MAX_NAME_CHARS: usize = 100;

const ITEM_KEY_PREFIX: &str = "field:";

/// What a field holds. Fixed when the field is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    /// `decimals` 0 holds whole numbers
    Number {
        decimals: u8,
    },
    /// An ISO "YYYY-MM-DD" date
    Date,
}

impl FieldKind {
    /// The stored `kind` string
    pub fn key(&self) -> &'static str {
        match self {
            FieldKind::Text => "text",
            FieldKind::Number { .. } => "number",
            FieldKind::Date => "date",
        }
    }
}

/// The field applies to an item whose `label_id` label has one of
/// `value_ids`. Ids, so renaming or deprecating keeps it working.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Condition {
    pub label_id: String,
    pub value_ids: Vec<String>,
}

/// A field definition, as stored in the space config and as exports and
/// templates carry it (`kind` flattened: `{"kind": "number", "decimals": 2}`)
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FieldDef {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(flatten)]
    pub kind: FieldKind,
    /// `None`: the field applies to every item
    #[serde(default)]
    pub applies_when: Option<Condition>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deprecated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deprecated_by: Option<String>,
}

impl FieldDef {
    /// Whether the field applies to an item with these labels (label id →
    /// value id)
    pub fn applies(&self, item_labels: &HashMap<String, String>) -> bool {
        match &self.applies_when {
            None => true,
            Some(condition) => item_labels
                .get(&condition.label_id)
                .is_some_and(|value_id| condition.value_ids.contains(value_id)),
        }
    }
}

/// A value as stored on an item
#[derive(Debug, Clone, PartialEq)]
pub enum StoredValue {
    Text(String),
    Number(f64),
}

impl StoredValue {
    pub fn to_any(&self) -> Any {
        match self {
            StoredValue::Text(s) => Any::String(s.as_str().into()),
            StoredValue::Number(x) => Any::Number(*x),
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            StoredValue::Text(s) => serde_json::Value::String(s.clone()),
            StoredValue::Number(x) => serde_json::Number::from_f64(*x)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
        }
    }
}

/// Why input can't be stored
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    NotANumber,
    /// More fraction digits than the field allows (`max` 0: whole numbers)
    TooManyDecimals {
        max: u8,
    },
    /// More than [`MAX_SIGNIFICANT_DIGITS`] digits
    TooManyDigits,
    /// More than [`MAX_TEXT_CHARS`] characters
    TooLong,
    /// Line breaks, control or bidi-override characters
    InvalidCharacters,
    NotADate,
}

impl ParseError {
    /// A stable snake_case code (the shared test fixture's `error`)
    pub fn code(&self) -> &'static str {
        match self {
            ParseError::NotANumber => "not_a_number",
            ParseError::TooManyDecimals { .. } => "too_many_decimals",
            ParseError::TooManyDigits => "too_many_digits",
            ParseError::TooLong => "too_long",
            ParseError::InvalidCharacters => "invalid_characters",
            ParseError::NotADate => "not_a_date",
        }
    }
}

/// The item Y.Map key holding a field's value
pub fn item_key(field_id: &str) -> String {
    format!("{ITEM_KEY_PREFIX}{field_id}")
}

/// A field name the app accepts: not blank, at most [`MAX_NAME_CHARS`] once
/// trimmed, no control or bidi-override characters
pub fn is_valid_name(name: &str) -> bool {
    let name = name.trim_matches(is_trimmed_space);
    !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && !name.chars().any(is_forbidden_char)
}

/// A stored value from JSON: a string or a number; anything else isn't one
pub fn stored_value_from_json(value: &serde_json::Value) -> Option<StoredValue> {
    match value {
        serde_json::Value::String(s) => Some(StoredValue::Text(s.clone())),
        serde_json::Value::Number(n) => n.as_f64().map(StoredValue::Number),
        _ => None,
    }
}

/// The field id in an item Y.Map key, when the key holds a field value
pub fn field_id_of_key(key: &str) -> Option<&str> {
    key.strip_prefix(ITEM_KEY_PREFIX)
}

// ============================================================================
// Parsing input
// ============================================================================

/// Parse text input for a field: `Ok(None)` clears it (empty input).
pub fn parse(kind: FieldKind, input: &str) -> Result<Option<StoredValue>, ParseError> {
    let trimmed = input.trim_matches(is_trimmed_space);
    if trimmed.is_empty() {
        return Ok(None);
    }
    match kind {
        FieldKind::Text => parse_text(trimmed),
        FieldKind::Number { decimals } => parse_number(trimmed, decimals),
        FieldKind::Date => {
            if is_iso_date(trimmed) {
                Ok(StoredValue::Text(trimmed.to_string()))
            } else {
                Err(ParseError::NotADate)
            }
        }
    }
    .map(Some)
}

fn parse_text(text: &str) -> Result<StoredValue, ParseError> {
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(ParseError::TooLong);
    }
    if text.chars().any(is_forbidden_char) {
        return Err(ParseError::InvalidCharacters);
    }
    Ok(StoredValue::Text(text.to_string()))
}

/// The whitespace trimmed around input: the client's set (Gleam's
/// `string.trim`), narrower than Unicode White_Space. A no-break space is
/// kept, as the client keeps it.
fn is_trimmed_space(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Control characters (C0, DEL, C1), line and paragraph separators, and the
/// bidi embedding/override/isolate controls (text-spoofing vectors)
fn is_forbidden_char(c: char) -> bool {
    let n = c as u32;
    n < 0x20
        || (0x7F..=0x9F).contains(&n)
        || n == 0x2028
        || n == 0x2029
        || (0x202A..=0x202E).contains(&n)
        || (0x2066..=0x2069).contains(&n)
}

/// Digits with an optional sign and at most one decimal separator, `.` or
/// `,`; no thousands separators. The digits are checked as written, so the
/// decimals and significant-digit limits are exact.
fn parse_number(text: &str, decimals: u8) -> Result<StoredValue, ParseError> {
    let (sign, unsigned) = match text.as_bytes().first() {
        Some(b'-') => ("-", &text[1..]),
        Some(b'+') => ("", &text[1..]),
        _ => ("", text),
    };
    let normalized = unsigned.replace(',', ".");
    let mut parts = normalized.split('.');
    let whole = parts.next().unwrap_or("");
    let fraction = parts.next().unwrap_or("");
    if parts.next().is_some() {
        return Err(ParseError::NotANumber);
    }
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(whole) || !all_digits(fraction) || (whole.is_empty() && fraction.is_empty()) {
        return Err(ParseError::NotANumber);
    }
    let fraction = fraction.trim_end_matches('0');
    let whole_digits = whole.trim_start_matches('0');
    let significant = if whole_digits.is_empty() {
        fraction.trim_start_matches('0').len()
    } else {
        whole_digits.len() + fraction.len()
    };
    if fraction.len() > decimals as usize {
        return Err(ParseError::TooManyDecimals { max: decimals });
    }
    if significant > MAX_SIGNIFICANT_DIGITS {
        return Err(ParseError::TooManyDigits);
    }
    let or_zero = |s: &str| {
        if s.is_empty() {
            "0".to_string()
        } else {
            s.to_string()
        }
    };
    let literal = format!("{sign}{}.{}", or_zero(whole_digits), or_zero(fraction));
    match literal.parse::<f64>() {
        // -0 and 0 are the same value
        Ok(x) => Ok(StoredValue::Number(if x == 0.0 { 0.0 } else { x })),
        Err(_) => Err(ParseError::NotANumber),
    }
}

/// A real calendar date written "YYYY-MM-DD"
pub fn is_iso_date(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    let [y, m, d] = parts.as_slice() else {
        return false;
    };
    if y.len() != 4 || m.len() != 2 || d.len() != 2 {
        return false;
    }
    if ![y, m, d]
        .iter()
        .all(|p| p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) = (y.parse::<u32>(), m.parse::<u32>(), d.parse::<u32>())
    else {
        return false;
    };
    let days_in_month = match month {
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return false,
    };
    (1..=days_in_month).contains(&day)
}

/// Whether a stored value fits its field. A number fits when its shortest
/// round-trip text (Rust's `Display`, like JS `String(x)`) parses back to it
/// within the field's decimals and digits.
pub fn is_valid(kind: FieldKind, value: &StoredValue) -> bool {
    match (kind, value) {
        (FieldKind::Text, StoredValue::Text(s)) => parse(kind, s) == Ok(Some(value.clone())),
        (FieldKind::Date, StoredValue::Text(s)) => is_iso_date(s),
        (FieldKind::Number { .. }, StoredValue::Number(x)) => {
            parse(kind, &x.to_string()) == Ok(Some(value.clone()))
        }
        _ => false,
    }
}

// ============================================================================
// Reading Yjs
// ============================================================================

/// The space's field definitions in display order (`fields_order`, first
/// copy of each id), deprecated ones included. A field missing from the
/// order, or whose kind this version doesn't know, is left out.
pub fn read_definitions<T: ReadTxn>(txn: &T, config: &MapRef) -> Vec<FieldDef> {
    let Some(Out::YMap(fields)) = config.get(txn, "fields") else {
        return Vec::new();
    };
    let Some(Out::YArray(order)) = config.get(txn, "fields_order") else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    order
        .iter(txn)
        .filter_map(|entry| match entry {
            Out::Any(Any::String(id)) => Some(id.to_string()),
            _ => None,
        })
        .filter(|id| seen.insert(id.clone()))
        .filter_map(|id| match fields.get(txn, &id) {
            Some(Out::YMap(field)) => read_definition(txn, &field),
            _ => None,
        })
        .collect()
}

fn read_definition<T: ReadTxn>(txn: &T, field: &MapRef) -> Option<FieldDef> {
    let id = read_string(txn, field, "id")?;
    let name = read_string(txn, field, "name")?;
    let kind = match read_string(txn, field, "kind")?.as_str() {
        "text" => FieldKind::Text,
        "date" => FieldKind::Date,
        "number" => FieldKind::Number {
            decimals: read_number(txn, field, "decimals")
                .map(|d| d.clamp(0.0, MAX_DECIMALS as f64) as u8)
                .unwrap_or(0),
        },
        _ => return None,
    };
    let applies_when = match field.get(txn, "applies_when") {
        Some(Out::YMap(condition)) => read_string(txn, &condition, "label_id").map(|label_id| {
            let value_ids = match condition.get(txn, "value_ids") {
                Some(Out::YArray(values)) => values
                    .iter(txn)
                    .filter_map(|v| match v {
                        Out::Any(Any::String(s)) => Some(s.to_string()),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            Condition {
                label_id,
                value_ids,
            }
        }),
        _ => None,
    };
    Some(FieldDef {
        id,
        name,
        description: read_string(txn, field, "description"),
        kind,
        applies_when,
        deprecated: matches!(
            field.get(txn, "deprecated"),
            Some(Out::Any(Any::Bool(true)))
        ),
        deprecated_at: read_string(txn, field, "deprecated_at"),
        deprecated_by: read_string(txn, field, "deprecated_by"),
    })
}

/// An item's stored values (field id → value). An entry that is neither a
/// string nor a number can't be shown and is left out.
pub fn read_item_values<T: ReadTxn>(txn: &T, item: &MapRef) -> HashMap<String, StoredValue> {
    item.iter(txn)
        .filter_map(|(key, value)| {
            let field_id = field_id_of_key(key)?;
            stored_value(&value).map(|v| (field_id.to_string(), v))
        })
        .collect()
}

/// An item's labels (label id → value id), what a field's condition is
/// judged on
pub fn read_item_labels<T: ReadTxn>(txn: &T, item: &MapRef) -> HashMap<String, String> {
    match item.get(txn, "labels") {
        Some(Out::YMap(labels)) => labels
            .iter(txn)
            .filter_map(|(label_id, value)| match value {
                Out::Any(Any::String(value_id)) => {
                    Some((label_id.to_string(), value_id.to_string()))
                }
                _ => None,
            })
            .collect(),
        _ => HashMap::new(),
    }
}

/// A stored value from a Yjs entry: a string or a number. Browsers write
/// numbers as f64 (`Any::Number`); other writers may use `BigInt`.
pub fn stored_value(value: &Out) -> Option<StoredValue> {
    match value {
        Out::Any(Any::String(s)) => Some(StoredValue::Text(s.to_string())),
        Out::Any(Any::Number(x)) => Some(StoredValue::Number(*x)),
        Out::Any(Any::BigInt(n)) => Some(StoredValue::Number(*n as f64)),
        _ => None,
    }
}

// ============================================================================
// Writing Yjs (import, template instantiation)
// ============================================================================

/// Write field definitions into a new space's config, in order: a `fields`
/// map and `fields_order`, laid out as the app writes them. Nothing when
/// there are none.
pub fn write_definitions(txn: &mut TransactionMut, config: &MapRef, defs: &[FieldDef]) {
    if defs.is_empty() {
        return;
    }
    let fields = config.insert(txn, "fields", MapPrelim::default());
    let order = config.insert(txn, "fields_order", ArrayPrelim::default());
    let opt = |value: &Option<String>| match value {
        Some(s) => Any::String(s.as_str().into()),
        None => Any::Null,
    };
    for def in defs {
        let field = fields.insert(txn, def.id.as_str(), MapPrelim::default());
        field.insert(txn, "id", def.id.as_str());
        field.insert(txn, "name", def.name.as_str());
        field.insert(txn, "description", opt(&def.description));
        field.insert(txn, "kind", def.kind.key());
        if let FieldKind::Number { decimals } = def.kind {
            field.insert(
                txn,
                "decimals",
                Any::Number(decimals.min(MAX_DECIMALS) as f64),
            );
        }
        if let Some(condition) = &def.applies_when {
            let applies_when = field.insert(txn, "applies_when", MapPrelim::default());
            applies_when.insert(txn, "label_id", condition.label_id.as_str());
            let values = applies_when.insert(txn, "value_ids", ArrayPrelim::default());
            for value_id in &condition.value_ids {
                values.push_back(txn, value_id.as_str());
            }
        }
        field.insert(txn, "deprecated", def.deprecated);
        field.insert(txn, "deprecated_at", opt(&def.deprecated_at));
        field.insert(txn, "deprecated_by", opt(&def.deprecated_by));
        order.push_back(txn, def.id.as_str());
    }
}

/// Write an item's field values (`field:{id}` keys). Strings and numbers are
/// written as they are (a value that doesn't fit its field is shown marked,
/// not dropped); anything else can't be a value and is left out.
pub fn write_item_values(
    txn: &mut TransactionMut,
    item: &MapRef,
    values: &HashMap<String, serde_json::Value>,
) {
    for (field_id, value) in values {
        let any = match value {
            serde_json::Value::String(s) => Some(Any::String(s.as_str().into())),
            serde_json::Value::Number(n) => n.as_f64().map(Any::Number),
            _ => None,
        };
        if let Some(any) = any {
            item.insert(txn, item_key(field_id), any);
        }
    }
}

/// An item's stored values as JSON (field id → string | number), for exports
/// and templates
pub fn read_item_values_json<T: ReadTxn>(
    txn: &T,
    item: &MapRef,
) -> HashMap<String, serde_json::Value> {
    read_item_values(txn, item)
        .into_iter()
        .map(|(id, value)| (id, value.to_json()))
        .collect()
}

fn read_string<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Option<String> {
    match map.get(txn, key) {
        Some(Out::Any(Any::String(s))) => Some(s.to_string()),
        _ => None,
    }
}

fn read_number<T: ReadTxn>(txn: &T, map: &MapRef, key: &str) -> Option<f64> {
    match map.get(txn, key) {
        Some(Out::Any(Any::Number(x))) => Some(x),
        Some(Out::Any(Any::BigInt(n))) => Some(n as f64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yrs::{Doc, MapPrelim, Transact, WriteTxn};

    #[test]
    fn applies_follows_the_items_label() {
        let mut def = FieldDef {
            id: "serial".into(),
            name: "Serial".into(),
            description: None,
            kind: FieldKind::Text,
            applies_when: None,
            deprecated: false,
            deprecated_at: None,
            deprecated_by: None,
        };
        let bug: HashMap<String, String> = [("type".into(), "bug".into())].into();
        assert!(def.applies(&HashMap::new()));
        def.applies_when = Some(Condition {
            label_id: "type".into(),
            value_ids: vec!["bug".into(), "incident".into()],
        });
        assert!(def.applies(&bug));
        assert!(!def.applies(&[("type".into(), "feature".into())].into()));
        assert!(!def.applies(&HashMap::new()));
    }

    #[test]
    fn reads_definitions_in_order_and_item_values() {
        let doc = Doc::new();
        {
            let mut txn = doc.transact_mut();
            let config = txn.get_or_insert_map("config");
            let fields = config.insert(&mut txn, "fields", MapPrelim::default());
            for (id, kind) in [
                ("hours", "number"),
                ("serial", "text"),
                ("future", "hologram"),
            ] {
                let f = fields.insert(&mut txn, id, MapPrelim::default());
                f.insert(&mut txn, "id", id);
                f.insert(&mut txn, "name", id);
                f.insert(&mut txn, "kind", kind);
                if id == "hours" {
                    f.insert(&mut txn, "decimals", 2.0);
                }
                if id == "serial" {
                    f.insert(&mut txn, "deprecated", true);
                    let c = f.insert(&mut txn, "applies_when", MapPrelim::default());
                    c.insert(&mut txn, "label_id", "type");
                    c.insert(&mut txn, "value_ids", yrs::ArrayPrelim::from(["bug"]));
                }
            }
            // Duplicates from concurrent moves; an unknown kind; an id with no definition
            config.insert(
                &mut txn,
                "fields_order",
                yrs::ArrayPrelim::from(["serial", "hours", "serial", "future", "gone"]),
            );
            let items = txn.get_or_insert_map("items");
            let item = items.insert(&mut txn, "i1", MapPrelim::default());
            item.insert(&mut txn, "title", "Crash");
            item.insert(&mut txn, item_key("serial").as_str(), "SN-1");
            item.insert(&mut txn, item_key("hours").as_str(), 2.5);
            item.insert(&mut txn, item_key("odd").as_str(), true);
        }
        let txn = doc.transact();
        let config = txn.get_map("config").unwrap();
        let defs = read_definitions(&txn, &config);
        assert_eq!(
            defs.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            ["serial", "hours"]
        );
        assert_eq!(defs[1].kind, FieldKind::Number { decimals: 2 });
        assert!(defs[0].deprecated);
        assert_eq!(
            defs[0].applies_when,
            Some(Condition {
                label_id: "type".into(),
                value_ids: vec!["bug".into()]
            })
        );

        let items = txn.get_map("items").unwrap();
        let Some(Out::YMap(item)) = items.get(&txn, "i1") else {
            panic!("item");
        };
        let values = read_item_values(&txn, &item);
        assert_eq!(values.len(), 2);
        assert_eq!(values["serial"], StoredValue::Text("SN-1".into()));
        assert_eq!(values["hours"], StoredValue::Number(2.5));
    }
}
