//! Template spec — the friendly authoring format for Wodo-provided default
//! templates (hand-authored YAML).
//!
//! [`TemplateSpec`] mirrors the hand-authored YAML: everything is referenced
//! by name/key, dates are day-offsets from the reference date, and rich text
//! (overview, item descriptions, doc bodies, comments) is Markdown.
//! [`spec_to_template_content`] resolves every reference to a fresh UUID and
//! produces a [`TemplateContent`] (schema v3) — the same blob the template
//! save handler writes, so instantiation is the untouched production path.
//!
//! The structs are plain serde (format-agnostic): YAML parsing lives with the
//! callers (the Wodo server's embedded registry and admin tooling), keeping
//! this crate free of a YAML dependency.
//!
//! Conversion is strict: a dangling name/key reference is an error, not a
//! skip — shipped specs are validated by unit tests at build time, never at
//! org-creation time.

use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;
use yrs::{Doc, ReadTxn, StateVector, Transact, WriteTxn};

use crate::fields::{self, Condition, FieldDef, FieldKind};
use crate::rich_text_markdown::{parse_markdown, write_nodes};
use crate::template::types::{
    TemplateComment, TemplateContent, TemplateCycleConfig, TemplateDocument, TemplateItem,
    TemplateLabelDef, TemplateLabelValue, TemplateLabels, TemplateMilestoneDef, TemplateMilestones,
    TemplateOwnersDefault, TemplateShortIdConfig, TemplateViewDef, TemplateViews,
    TEMPLATE_SCHEMA_VERSION,
};

// ─── Spec — the YAML shape ───────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct TemplateSpec {
    pub template: TemplateMetaSpec,
    #[serde(default)]
    pub labels: Vec<LabelSpec>,
    #[serde(default)]
    pub fields: Vec<FieldSpec>,
    #[serde(default)]
    pub cycles: Option<CycleConfigSpec>,
    #[serde(default)]
    pub milestones: Vec<MilestoneSpec>,
    #[serde(default)]
    pub views: Vec<ViewSpec>,
    #[serde(default)]
    pub items: Vec<ItemSpec>,
    #[serde(default)]
    pub documents: Vec<DocSpec>,
}

/// Template-row metadata plus the space overview. `name`/`description` feed
/// the `templates` table (not the content blob); consumed by the seeding
/// service.
#[derive(Debug, Deserialize)]
pub struct TemplateMetaSpec {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub short_id_prefix: Option<String>,
    /// Markdown → the space's overview page (`overview_yjs`).
    #[serde(default)]
    pub overview: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LabelSpec {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub primary: bool,
    pub values: Vec<ValueSpec>,
}

#[derive(Debug, Deserialize)]
pub struct ValueSpec {
    pub name: String,
    pub color: String,
    /// Marks a completion state. A value with `prompt` must set this.
    #[serde(default)]
    pub completion: bool,
    /// Question asked when an item enters this completion state.
    /// Empty/absent = complete silently.
    #[serde(default)]
    pub prompt: Option<String>,
}

/// Cycle auto-generation config. Presence in the spec = cycles enabled
/// (set `enabled: false` to ship the config switched off).
#[derive(Debug, Deserialize)]
pub struct CycleConfigSpec {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_pattern")]
    pub pattern: String,
    #[serde(default = "default_start_day")]
    pub start_day: String,
    #[serde(default = "default_prefix")]
    pub prefix: String,
    #[serde(default = "default_generate_ahead")]
    pub generate_ahead: i64,
    #[serde(default = "default_retain_past")]
    pub retain_past: i64,
}

fn default_true() -> bool {
    true
}
fn default_pattern() -> String {
    "biweekly".to_string()
}
fn default_start_day() -> String {
    "monday".to_string()
}
fn default_prefix() -> String {
    "Sprint".to_string()
}
fn default_generate_ahead() -> i64 {
    4
}
fn default_retain_past() -> i64 {
    1
}

#[derive(Debug, Deserialize)]
pub struct MilestoneSpec {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Days from the reference date (T=0); re-anchored at instantiation.
    #[serde(default)]
    pub offset_days: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct ViewSpec {
    pub name: String,
    /// "board" | "table" | "timeline"
    pub view_type: String,
    /// Column grouping: a label name, or "milestone" / "cycle".
    #[serde(default)]
    pub columns: Option<String>,
    /// Row grouping (matrix views): same domain as `columns`.
    #[serde(default)]
    pub rows: Option<String>,
    /// Timeline zoom: "d" | "w" | "m" | "q".
    #[serde(default)]
    pub zoom: Option<String>,
}

/// A custom field: `type` text, number (with `decimals`) or date.
/// `applies_when` names a label and the values it applies for; without it
/// the field applies to every item.
#[derive(Debug, Deserialize)]
pub struct FieldSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    /// Number fields only, 0..10
    #[serde(default)]
    pub decimals: Option<u8>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub applies_when: Option<AppliesWhenSpec>,
}

#[derive(Debug, Deserialize)]
pub struct AppliesWhenSpec {
    /// Label name
    pub label: String,
    /// Value names
    pub values: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ItemSpec {
    pub key: String,
    pub title: String,
    /// Label name → value name.
    #[serde(default)]
    pub labels: HashMap<String, String>,
    /// Field name → value: text as a (quoted) string, a number as a number,
    /// a date as a day offset like `due`. A field must apply to the item's
    /// labels.
    #[serde(default)]
    pub fields: HashMap<String, serde_json::Value>,
    /// Milestone key.
    #[serde(default)]
    pub milestone: Option<String>,
    /// Day offsets from the reference date.
    #[serde(default)]
    pub start: Option<i64>,
    #[serde(default)]
    pub due: Option<i64>,
    /// Parent item key.
    #[serde(default)]
    pub parent: Option<String>,
    /// Blocking item keys.
    #[serde(default)]
    pub blocked_by: Vec<String>,
    /// Markdown → `description_yjs`.
    #[serde(default)]
    pub description: Option<String>,
    /// Markdown → `completion_note_yjs`, for pre-completed samples. The item
    /// must carry a completion-state label value with a non-empty prompt.
    #[serde(default)]
    pub completion_note: Option<String>,
    #[serde(default)]
    pub comments: Vec<CommentSpec>,
}

/// A root comment (no threading in specs — curated content, not history).
#[derive(Debug, Deserialize)]
pub struct CommentSpec {
    /// Display name snapshot, e.g. "Wodo Team".
    pub author: String,
    /// Seconds relative to the reference date at T00:00:00Z; negative = past.
    #[serde(default)]
    pub at_seconds: i64,
    /// Markdown → comment `content_yjs`.
    pub body: String,
}

#[derive(Debug, Deserialize)]
pub struct DocSpec {
    pub title: String,
    /// Label name → value name.
    #[serde(default)]
    pub labels: HashMap<String, String>,
    #[serde(default)]
    pub is_template: bool,
    /// Only the "creator" sentinel is supported (real UUIDs are org-specific).
    #[serde(default)]
    pub owners: Option<String>,
    #[serde(default)]
    pub review_cadence_days: Option<i32>,
    /// Parent item key.
    #[serde(default)]
    pub parent_item: Option<String>,
    /// Parent milestone key.
    #[serde(default)]
    pub parent_milestone: Option<String>,
    /// Markdown → `content_yjs`.
    #[serde(default)]
    pub body: Option<String>,
}

// ─── Conversion ──────────────────────────────────────────────────────────────

/// Resolve a [`TemplateSpec`] into a [`TemplateContent`] blob (schema v3).
///
/// Fresh UUIDs are generated for every entity; name/key references are
/// resolved or rejected. The result is what `create_template` would have
/// written — instantiation needs no special-casing.
pub fn spec_to_template_content(spec: &TemplateSpec) -> Result<TemplateContent, String> {
    // Labels: name → (label_id, value name → value_id)
    let mut labels_order = Vec::new();
    let mut label_defs = HashMap::new();
    let mut primary_label_id = None;
    let mut label_lookup: HashMap<&str, (String, HashMap<&str, String>)> = HashMap::new();

    for label in &spec.labels {
        if label_lookup.contains_key(label.name.as_str()) {
            return Err(format!("duplicate label name '{}'", label.name));
        }
        let label_id = Uuid::new_v4().to_string();
        if label.primary {
            if primary_label_id.is_some() {
                return Err(format!(
                    "more than one primary label ('{}' and an earlier one)",
                    label.name
                ));
            }
            primary_label_id = Some(label_id.clone());
        }

        let mut values_order = Vec::new();
        let mut values = HashMap::new();
        let mut value_lookup = HashMap::new();
        for value in &label.values {
            if value.prompt.as_deref().is_some_and(|p| !p.is_empty()) && !value.completion {
                return Err(format!(
                    "label '{}' value '{}' has a prompt but completion: false",
                    label.name, value.name
                ));
            }
            if value_lookup.contains_key(value.name.as_str()) {
                return Err(format!(
                    "duplicate value '{}' in label '{}'",
                    value.name, label.name
                ));
            }
            let value_id = Uuid::new_v4().to_string();
            values_order.push(value_id.clone());
            values.insert(
                value_id.clone(),
                TemplateLabelValue {
                    id: value_id.clone(),
                    name: value.name.clone(),
                    color: value.color.clone(),
                    is_completion_state: value.completion,
                    completion_prompt: value.prompt.clone().filter(|p| !p.is_empty()),
                    ..Default::default()
                },
            );
            value_lookup.insert(value.name.as_str(), value_id);
        }

        labels_order.push(label_id.clone());
        label_defs.insert(
            label_id.clone(),
            TemplateLabelDef {
                id: label_id.clone(),
                name: label.name.clone(),
                description: label.description.clone().unwrap_or_default(),
                icon: label.icon.clone().unwrap_or_else(|| "circle".to_string()),
                values_order,
                values,
                ..Default::default()
            },
        );
        label_lookup.insert(label.name.as_str(), (label_id, value_lookup));
    }

    // Custom fields: fresh ids; conditions name a label and its values
    let fields = resolve_field_specs(
        &spec.fields,
        |label| label_lookup.get(label).map(|(id, _)| id.clone()),
        |label, value| {
            label_lookup
                .get(label)
                .and_then(|(_, values)| values.get(value).cloned())
        },
    )?;

    // Milestones: key → id
    let mut milestones_order = Vec::new();
    let mut milestone_defs = HashMap::new();
    let mut milestone_lookup: HashMap<&str, String> = HashMap::new();
    for ms in &spec.milestones {
        if milestone_lookup.contains_key(ms.key.as_str()) {
            return Err(format!("duplicate milestone key '{}'", ms.key));
        }
        let id = Uuid::new_v4().to_string();
        milestones_order.push(id.clone());
        milestone_defs.insert(
            id.clone(),
            TemplateMilestoneDef {
                id: id.clone(),
                name: ms.name.clone(),
                description: ms.description.clone(),
                offset_days: ms.offset_days,
            },
        );
        milestone_lookup.insert(ms.key.as_str(), id);
    }

    // Views
    let resolve_grouping = |g: &Option<String>, view: &str| -> Result<Option<String>, String> {
        match g.as_deref() {
            None => Ok(None),
            Some(g @ ("milestone" | "cycle")) => Ok(Some(g.to_string())),
            Some(name) => label_lookup
                .get(name)
                .map(|(id, _)| Some(id.clone()))
                .ok_or_else(|| format!("view '{}' groups by unknown label '{}'", view, name)),
        }
    };
    let mut views_order = Vec::new();
    let mut view_defs = HashMap::new();
    for view in &spec.views {
        let id = Uuid::new_v4().to_string();
        views_order.push(id.clone());
        view_defs.insert(
            id.clone(),
            TemplateViewDef {
                id: id.clone(),
                name: view.name.clone(),
                content_type: "items".to_string(),
                view_type: view.view_type.clone(),
                column_grouping: resolve_grouping(&view.columns, &view.name)?,
                row_grouping: resolve_grouping(&view.rows, &view.name)?,
                sort_order: "0".to_string(),
                show_archived: false,
                filters: None,
                zoom_level: view.zoom.clone(),
                table_columns: None,
            },
        );
    }

    // Items: key → id (two passes, so parent/blocked_by can point anywhere)
    let mut item_ids: HashMap<&str, String> = HashMap::new();
    for item in &spec.items {
        if item_ids
            .insert(item.key.as_str(), Uuid::new_v4().to_string())
            .is_some()
        {
            return Err(format!("duplicate item key '{}'", item.key));
        }
    }

    let resolve_item_labels = |item_labels: &HashMap<String, String>,
                               what: &str|
     -> Result<HashMap<String, String>, String> {
        item_labels
            .iter()
            .map(|(label_name, value_name)| {
                let (label_id, value_lookup) = label_lookup
                    .get(label_name.as_str())
                    .ok_or_else(|| format!("{} references unknown label '{}'", what, label_name))?;
                let value_id = value_lookup.get(value_name.as_str()).ok_or_else(|| {
                    format!(
                        "{} references unknown value '{}' of label '{}'",
                        what, value_name, label_name
                    )
                })?;
                Ok((label_id.clone(), value_id.clone()))
            })
            .collect()
    };

    // Completion-note sanity: the deriving lookup in the instantiator needs a
    // prompted completion value on the item — validate here so a silent-drop
    // can't ship.
    let has_prompted_completion = |item: &ItemSpec| -> bool {
        item.labels.iter().any(|(label_name, value_name)| {
            spec.labels
                .iter()
                .find(|l| &l.name == label_name)
                .and_then(|l| l.values.iter().find(|v| &v.name == value_name))
                .is_some_and(|v| v.completion && v.prompt.as_deref().is_some_and(|p| !p.is_empty()))
        })
    };

    let mut items = Vec::new();
    for item in &spec.items {
        let what = format!("item '{}'", item.key);
        let milestone_id = item
            .milestone
            .as_deref()
            .map(|key| {
                milestone_lookup
                    .get(key)
                    .cloned()
                    .ok_or_else(|| format!("{} references unknown milestone '{}'", what, key))
            })
            .transpose()?;
        let parent_id = item
            .parent
            .as_deref()
            .map(|key| {
                item_ids
                    .get(key)
                    .cloned()
                    .ok_or_else(|| format!("{} references unknown parent '{}'", what, key))
            })
            .transpose()?;
        let blocked_by = item
            .blocked_by
            .iter()
            .map(|key| {
                item_ids
                    .get(key.as_str())
                    .cloned()
                    .ok_or_else(|| format!("{} blocked_by unknown item '{}'", what, key))
            })
            .collect::<Result<Vec<_>, _>>()?;

        if item.completion_note.is_some() && !has_prompted_completion(item) {
            return Err(format!(
                "{} has a completion_note but no completion-state label value with a prompt",
                what
            ));
        }

        let comments = item
            .comments
            .iter()
            .map(|c| {
                Ok(TemplateComment {
                    id: Uuid::new_v4().to_string(),
                    author_name: c.author.clone(),
                    content_yjs: markdown_to_content_base64(Some(&c.body), &what)?,
                    created_at_offset_seconds: c.at_seconds,
                    parent_id: None,
                })
            })
            .collect::<Result<_, String>>()?;

        let labels = resolve_item_labels(&item.labels, &what)?;
        items.push(TemplateItem {
            fields: resolve_item_fields(&item.fields, &fields, &labels, &what)?,
            id: item_ids[item.key.as_str()].clone(),
            title: item.title.clone(),
            labels,
            due_date_offset_days: item.due,
            start_date_offset_days: item.start,
            milestone_id,
            cycle_id: None,
            parent_id,
            blocked_by,
            description_yjs: markdown_to_content_base64(item.description.as_deref(), &what)?,
            attachment_ids: Vec::new(),
            comments,
            completion_note_yjs: markdown_to_content_base64(
                item.completion_note.as_deref(),
                &what,
            )?,
        });
    }

    // Documents
    let mut seen_doc_titles = HashSet::new();
    let mut documents = Vec::new();
    for doc in &spec.documents {
        let what = format!("document '{}'", doc.title);
        if !seen_doc_titles.insert(doc.title.as_str()) {
            return Err(format!("duplicate {}", what));
        }
        match doc.owners.as_deref() {
            None | Some("creator") => {}
            Some(other) => {
                return Err(format!(
                    "{}: owners must be the \"creator\" sentinel, got '{}'",
                    what, other
                ))
            }
        }
        if doc.parent_item.is_some() && doc.parent_milestone.is_some() {
            return Err(format!(
                "{} has both parent_item and parent_milestone",
                what
            ));
        }
        let parent_item_id = doc
            .parent_item
            .as_deref()
            .map(|key| {
                item_ids
                    .get(key)
                    .cloned()
                    .ok_or_else(|| format!("{} references unknown item '{}'", what, key))
            })
            .transpose()?;
        let parent_milestone_id = doc
            .parent_milestone
            .as_deref()
            .map(|key| {
                milestone_lookup
                    .get(key)
                    .cloned()
                    .ok_or_else(|| format!("{} references unknown milestone '{}'", what, key))
            })
            .transpose()?;

        documents.push(TemplateDocument {
            id: Uuid::new_v4().to_string(),
            title: doc.title.clone(),
            labels: resolve_item_labels(&doc.labels, &what)?,
            content_yjs: markdown_to_content_base64(doc.body.as_deref(), &what)?,
            owners_default: match doc.owners.as_deref() {
                Some("creator") => TemplateOwnersDefault {
                    users: vec!["creator".to_string()],
                    teams: Vec::new(),
                },
                _ => TemplateOwnersDefault::default(),
            },
            review_cadence_days: doc.review_cadence_days,
            is_template: doc.is_template,
            parent_item_id,
            parent_milestone_id,
        });
    }

    Ok(TemplateContent {
        fields,
        schema_version: TEMPLATE_SCHEMA_VERSION,
        source_space_id: None,
        attachments: Vec::new(),
        labels: TemplateLabels {
            order: labels_order,
            primary_label_id,
            definitions: label_defs,
        },
        milestones: TemplateMilestones {
            order: milestones_order,
            definitions: milestone_defs,
        },
        cycle_config: spec.cycles.as_ref().map(|c| TemplateCycleConfig {
            enabled: c.enabled,
            pattern: c.pattern.clone(),
            start_day: c.start_day.clone(),
            prefix: c.prefix.clone(),
            generate_ahead: c.generate_ahead,
            retain_past: c.retain_past,
        }),
        short_id_config: spec.template.short_id_prefix.as_ref().map(|prefix| {
            TemplateShortIdConfig {
                prefix: prefix.clone(),
                visible: true,
            }
        }),
        archive_config: None,
        views: TemplateViews {
            order: views_order,
            definitions: view_defs,
        },
        items,
        documents,
        overview_yjs: markdown_to_content_base64(spec.template.overview.as_deref(), "overview")?,
    })
}

/// Markdown → standalone Yjs doc with root `XmlFragment` "content", encoded
/// as a base64 state update — the blob convention shared by every `*_yjs`
/// field (see `instantiator::decode_base64_to_xml_fragment`). The markdown
/// is read as an MCP write reads it, plus the editor's tags; a tag that
/// can't be written is an error naming `what`. Shared with the demo-data
/// seeder.
pub fn markdown_to_content_base64(
    markdown: Option<&str>,
    what: &str,
) -> Result<Option<String>, String> {
    use base64::Engine as _;

    let trimmed = markdown.unwrap_or_default().trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let nodes = parse_markdown(trimmed, None).map_err(|e| format!("{what}: {e}"))?;
    let doc = Doc::new();
    {
        let mut txn = doc.transact_mut();
        let frag = txn.get_or_insert_xml_fragment("content");
        write_nodes(&mut txn, &frag, &nodes);
    }
    let bytes = {
        let txn = doc.transact();
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    Ok(Some(
        base64::engine::general_purpose::STANDARD.encode(&bytes),
    ))
}

/// Field specs as definitions with fresh ids. `label_id` resolves a label
/// name, `value_id` a label's value name, for `applies_when` conditions.
/// Shared with the demo-data seeder.
pub fn resolve_field_specs(
    specs: &[FieldSpec],
    label_id: impl Fn(&str) -> Option<String>,
    value_id: impl Fn(&str, &str) -> Option<String>,
) -> Result<Vec<FieldDef>, String> {
    let mut fields: Vec<FieldDef> = Vec::new();
    for spec_field in specs {
        let name = spec_field.name.trim();
        if name.is_empty() {
            return Err("a field has no name".into());
        }
        if fields
            .iter()
            .any(|f| f.name.to_lowercase() == name.to_lowercase())
        {
            return Err(format!("duplicate field name '{name}'"));
        }
        if !fields::is_valid_name(name) {
            return Err(format!(
                "field name '{name}' is too long or has control characters"
            ));
        }
        let kind = match (spec_field.kind.as_str(), spec_field.decimals) {
            ("number", Some(decimals)) if decimals > fields::MAX_DECIMALS => {
                return Err(format!(
                    "field '{name}' has {decimals} decimals; at most {}",
                    fields::MAX_DECIMALS
                ))
            }
            ("number", decimals) => FieldKind::Number {
                decimals: decimals.unwrap_or(0),
            },
            (_, Some(_)) => return Err(format!("field '{name}' has decimals but isn't a number")),
            ("text", None) => FieldKind::Text,
            ("date", None) => FieldKind::Date,
            (other, None) => return Err(format!("field '{name}' has unknown type '{other}'")),
        };
        let applies_when = match &spec_field.applies_when {
            None => None,
            Some(condition) => {
                let label_id = label_id(&condition.label).ok_or_else(|| {
                    format!(
                        "field '{name}' applies when unknown label '{}'",
                        condition.label
                    )
                })?;
                let value_ids = condition
                    .values
                    .iter()
                    .map(|v| {
                        value_id(&condition.label, v).ok_or_else(|| {
                            format!(
                                "field '{name}' applies when unknown value '{v}' of label '{}'",
                                condition.label
                            )
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if value_ids.is_empty() {
                    return Err(format!(
                        "field '{name}' applies when no value of '{}'",
                        condition.label
                    ));
                }
                Some(Condition {
                    label_id,
                    value_ids,
                })
            }
        };
        fields.push(FieldDef {
            id: Uuid::new_v4().to_string(),
            name: name.to_string(),
            description: spec_field.description.clone(),
            kind,
            applies_when,
            deprecated: false,
            deprecated_at: None,
            deprecated_by: None,
        });
    }

    if fields.len() > fields::MAX_ACTIVE_FIELDS {
        return Err(format!(
            "{} fields; a space has at most {}",
            fields.len(),
            fields::MAX_ACTIVE_FIELDS
        ));
    }
    Ok(fields)
}

/// An item's field values by field name into field id → template value:
/// text as written, a number parsed as the app parses typed input, a date
/// as a day offset. A field must apply to the item's labels (ids); two names
/// for one field are an error.
pub fn resolve_item_fields(
    values: &HashMap<String, serde_json::Value>,
    fields: &[FieldDef],
    labels: &HashMap<String, String>,
    what: &str,
) -> Result<HashMap<String, serde_json::Value>, String> {
    let mut resolved = HashMap::new();
    for (name, value) in values {
        let field = fields
            .iter()
            .find(|f| f.name.to_lowercase() == name.to_lowercase())
            .ok_or_else(|| format!("{what} references unknown field '{name}'"))?;
        let template_value = match (field.kind, value) {
            // YAML reads 1.10 as a number: text must be quoted to stay text
            (FieldKind::Text, serde_json::Value::String(s)) => fields::parse(field.kind, s)
                .map_err(|e| format!("{what} field '{name}': {}", e.code()))?
                .map(|v| v.to_json()),
            (FieldKind::Number { .. }, serde_json::Value::String(s)) => {
                fields::parse(field.kind, s)
                    .map_err(|e| format!("{what} field '{name}': {}", e.code()))?
                    .map(|v| v.to_json())
            }
            (FieldKind::Number { .. }, serde_json::Value::Number(n)) => {
                let text = n
                    .as_f64()
                    .map(|x| x.to_string())
                    .unwrap_or_else(|| n.to_string());
                fields::parse(field.kind, &text)
                    .map_err(|e| format!("{what} field '{name}': {}", e.code()))?
                    .map(|v| v.to_json())
            }
            (FieldKind::Date, serde_json::Value::Number(n)) if n.is_i64() => Some(value.clone()),
            (FieldKind::Text, _) => {
                return Err(format!("{what} field '{name}': quote text values"))
            }
            (FieldKind::Date, _) => {
                return Err(format!(
                    "{what} field '{name}': give a date as a day offset, like due"
                ))
            }
            (FieldKind::Number { .. }, _) => {
                return Err(format!("{what} field '{name}': not a number"))
            }
        };
        let Some(template_value) = template_value else {
            continue;
        };
        if !field.applies(labels) {
            return Err(format!(
                "{what} sets field '{name}', which doesn't apply to its labels"
            ));
        }
        if resolved.insert(field.id.clone(), template_value).is_some() {
            return Err(format!("{what} names field '{}' twice", field.name));
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_spec(yaml: &str) -> TemplateSpec {
        serde_saphyr::from_str(yaml).expect("spec parses")
    }

    const SIMPLE: &str = r#"
template:
  name: Simple Tasks
  description: A no-frills task board.
  overview: |
    # Welcome
    Drag cards between columns.
labels:
  - name: Status
    primary: true
    values:
      - { name: Todo, color: blue }
      - { name: Doing, color: orange }
      - { name: Done, color: green, completion: true }
      - { name: Cancelled, color: gray, completion: true, prompt: "Why was this cancelled?" }
items:
  - key: start
    title: Start here
    labels: { Status: Todo }
    description: |
      Open me to see how items work.
  - key: gone
    title: An abandoned idea
    labels: { Status: Cancelled }
    completion_note: We decided to focus elsewhere first.
documents:
  - title: Meeting notes
    is_template: true
  - title: Decision record
    is_template: true
    owners: creator
    review_cadence_days: 365
"#;

    const WITH_FIELDS: &str = r#"
template:
  name: Bugs
  description: Bugs with serial numbers.
labels:
  - name: Type
    values:
      - { name: Bug, color: red }
      - { name: Feature, color: green }
fields:
  - name: Serial number
    type: text
    applies_when: { label: Type, values: [Bug] }
  - name: Hours
    type: number
    decimals: 2
    description: Time spent
  - name: Found on
    type: date
items:
  - key: crash
    title: Crash on save
    labels: { Type: Bug }
    fields: { Serial number: "SN-1", Hours: 2.5, Found on: -3 }
  - key: idea
    title: An idea
    labels: { Type: Feature }
    fields: { hours: "1,25" }
"#;

    #[test]
    fn converts_fields_and_item_values() {
        let content = spec_to_template_content(&minimal_spec(WITH_FIELDS)).unwrap();
        assert_eq!(content.fields.len(), 3);
        let (serial, hours, found) = (&content.fields[0], &content.fields[1], &content.fields[2]);
        assert_eq!(found.kind, FieldKind::Date);
        assert_eq!(serial.name, "Serial number");
        assert_eq!(serial.kind, FieldKind::Text);
        let type_id = &content.labels.order[0];
        let condition = serial.applies_when.as_ref().unwrap();
        assert_eq!(&condition.label_id, type_id);
        let bug_id = &content.labels.definitions[type_id].values_order[0];
        assert_eq!(condition.value_ids, vec![bug_id.clone()]);
        assert_eq!(hours.kind, FieldKind::Number { decimals: 2 });
        assert_eq!(hours.description.as_deref(), Some("Time spent"));

        // A date stays a day offset, rebased when the template is used
        assert_eq!(
            content.items[0].fields,
            HashMap::from([
                (serial.id.clone(), serde_json::json!("SN-1")),
                (hours.id.clone(), serde_json::json!(2.5)),
                (found.id.clone(), serde_json::json!(-3)),
            ])
        );
        assert_eq!(
            content.items[1].fields,
            HashMap::from([(hours.id.clone(), serde_json::json!(1.25))])
        );
    }

    #[test]
    fn field_spec_errors_name_the_problem() {
        let error = |from: &str, to: &str| {
            spec_to_template_content(&minimal_spec(&WITH_FIELDS.replace(from, to))).unwrap_err()
        };
        assert!(error("values: [Bug]", "values: [Bugs]").contains("unknown value 'Bugs'"));
        assert!(error("{ label: Type,", "{ label: Kind,").contains("unknown label 'Kind'"));
        assert!(error("type: text", "type: url").contains("unknown type 'url'"));
        assert!(error("- name: Hours", "- name: serial NUMBER").contains("duplicate field name"));
        assert!(error("Found on: -3 }", "Size: 2 }").contains("unknown field 'Size'"));
        assert!(error("Hours: 2.5,", "Hours: 2.555,").contains("too_many_decimals"));
        assert!(error(r#""SN-1""#, "1.10").contains("quote text values"));
        assert!(error("Found on: -3", r#"Found on: "2026-01-01""#).contains("day offset"));
        assert!(error("Hours: 2.5,", "hours: 1, Hours: 2.5,").contains("twice"));
        assert!(error("decimals: 2", "decimals: 12").contains("at most 10"));
        assert!(error("type: date", "type: date\n    decimals: 1").contains("isn't a number"));
        let many: String = (0..26)
            .map(|i| format!("  - name: F{i}\n    type: text\n"))
            .collect();
        assert!(error("fields:\n", &format!("fields:\n{many}")).contains("at most 25"));
        // A feature can't carry a bug's serial number
        assert!(error(r#"{ hours: "1,25" }"#, "{ Serial number: SN-2 }")
            .contains("doesn't apply to its labels"));
    }

    #[test]
    fn converts_simple_spec() {
        let spec = minimal_spec(SIMPLE);
        let content = spec_to_template_content(&spec).unwrap();

        assert_eq!(content.schema_version, TEMPLATE_SCHEMA_VERSION);
        assert_eq!(content.labels.order.len(), 1);
        let status_id = &content.labels.order[0];
        assert_eq!(content.labels.primary_label_id.as_ref(), Some(status_id));

        let status = &content.labels.definitions[status_id];
        assert_eq!(status.values_order.len(), 4);
        let by_name: HashMap<&str, &TemplateLabelValue> = status
            .values
            .values()
            .map(|v| (v.name.as_str(), v))
            .collect();
        assert!(by_name["Done"].is_completion_state);
        assert_eq!(by_name["Done"].completion_prompt, None);
        assert!(by_name["Cancelled"].is_completion_state);
        assert_eq!(
            by_name["Cancelled"].completion_prompt.as_deref(),
            Some("Why was this cancelled?")
        );
        // values_order follows YAML order
        assert_eq!(status.values[&status.values_order[0]].name, "Todo");
        assert_eq!(status.values[&status.values_order[3]].name, "Cancelled");

        assert_eq!(content.items.len(), 2);
        assert!(content.items[0].description_yjs.is_some());
        assert!(content.items[1].completion_note_yjs.is_some());
        let cancelled_value_id = &by_name["Cancelled"].id;
        assert!(content.items[1]
            .labels
            .values()
            .any(|v| v == cancelled_value_id));

        assert_eq!(content.documents.len(), 2);
        let decision = &content.documents[1];
        assert!(decision.is_template);
        assert_eq!(decision.owners_default.users, vec!["creator"]);
        assert_eq!(decision.review_cadence_days, Some(365));

        assert!(content.overview_yjs.is_some());
        assert!(content.cycle_config.is_none());
        assert!(content.short_id_config.is_none());
    }

    #[test]
    fn resolves_relationships_and_groupings() {
        let spec = minimal_spec(
            r#"
template:
  name: T
  description: d
  short_id_prefix: DEV
labels:
  - name: Status
    primary: true
    values:
      - { name: Todo, color: blue }
  - name: Size
    values:
      - { name: S, color: green }
cycles: { pattern: biweekly }
milestones:
  - { key: beta, name: Beta, offset_days: 42 }
views:
  - { name: Plan, view_type: board, columns: Status, rows: Size }
  - { name: Roadmap, view_type: timeline, zoom: m }
items:
  - key: epic
    title: Epic
    labels: { Status: Todo }
    milestone: beta
    due: 42
  - key: sub
    title: Sub
    parent: epic
    blocked_by: [epic]
    comments:
      - { author: Wodo Team, at_seconds: -3600, body: "A **comment**." }
documents:
  - title: Spec
    parent_item: epic
"#,
        );
        let content = spec_to_template_content(&spec).unwrap();

        let epic = &content.items[0];
        let sub = &content.items[1];
        assert_eq!(sub.parent_id.as_ref(), Some(&epic.id));
        assert_eq!(sub.blocked_by, vec![epic.id.clone()]);
        assert_eq!(
            epic.milestone_id.as_ref(),
            Some(&content.milestones.order[0])
        );
        assert_eq!(epic.due_date_offset_days, Some(42));
        assert_eq!(sub.comments.len(), 1);
        assert_eq!(sub.comments[0].author_name, "Wodo Team");
        assert!(sub.comments[0].content_yjs.is_some());

        let cycle = content.cycle_config.unwrap();
        assert!(cycle.enabled);
        assert_eq!(cycle.pattern, "biweekly");
        assert_eq!(cycle.generate_ahead, 4);

        assert_eq!(content.short_id_config.unwrap().prefix, "DEV");

        let status_id = &content.labels.order[0];
        let size_id = &content.labels.order[1];
        let views: HashMap<&str, &TemplateViewDef> = content
            .views
            .definitions
            .values()
            .map(|v| (v.name.as_str(), v))
            .collect();
        assert_eq!(views["Plan"].column_grouping.as_ref(), Some(status_id));
        assert_eq!(views["Plan"].row_grouping.as_ref(), Some(size_id));
        assert_eq!(views["Roadmap"].zoom_level.as_deref(), Some("m"));

        assert_eq!(content.documents[0].parent_item_id.as_ref(), Some(&epic.id));
    }

    #[test]
    fn rejects_dangling_and_invalid_specs() {
        let base = r#"
template: { name: T, description: d }
labels:
  - name: Status
    primary: true
    values:
      - { name: Todo, color: blue }
"#;
        let cases: Vec<(String, &str)> = vec![
            (
                format!("{base}items:\n  - {{ key: a, title: A, labels: {{ Status: Nope }} }}\n"),
                "unknown value",
            ),
            (
                format!("{base}items:\n  - {{ key: a, title: A, blocked_by: [ghost] }}\n"),
                "blocked_by unknown item",
            ),
            (
                format!("{base}items:\n  - {{ key: a, title: A, milestone: ghost }}\n"),
                "unknown milestone",
            ),
            (
                format!("{base}items:\n  - {{ key: a, title: A, completion_note: why }}\n"),
                "completion_note",
            ),
            (
                format!("{base}views:\n  - {{ name: V, view_type: board, columns: Ghost }}\n"),
                "unknown label",
            ),
            (
                format!("{base}documents:\n  - {{ title: D, owners: someone }}\n"),
                "creator",
            ),
        ];
        for (yaml, needle) in cases {
            let spec = minimal_spec(&yaml);
            let err = spec_to_template_content(&spec).unwrap_err();
            assert!(
                err.contains(needle),
                "expected error containing '{needle}', got: {err}"
            );
        }

        // A prompt on a non-completion value is invalid.
        let spec = minimal_spec(
            r#"
template: { name: T, description: d }
labels:
  - name: Status
    values:
      - { name: Todo, color: blue, prompt: "Why?" }
"#,
        );
        assert!(spec_to_template_content(&spec)
            .unwrap_err()
            .contains("completion: false"));

        // Two primary labels are invalid.
        let spec = minimal_spec(
            r#"
template: { name: T, description: d }
labels:
  - name: A
    primary: true
    values: [{ name: X, color: blue }]
  - name: B
    primary: true
    values: [{ name: Y, color: red }]
"#,
        );
        assert!(spec_to_template_content(&spec)
            .unwrap_err()
            .contains("primary"));
    }

    #[test]
    fn markdown_blob_roundtrips_through_fragment_decode() {
        use yrs::GetString;

        let b64 = markdown_to_content_base64(Some("# Title\n\nBody with **bold**."), "test")
            .unwrap()
            .unwrap();
        let doc = Doc::new();
        let mut txn = doc.transact_mut();
        let frag = txn.get_or_insert_xml_fragment("target");
        crate::template::instantiator::decode_base64_to_xml_fragment(
            &b64,
            "content",
            &mut txn,
            &frag,
            &HashMap::new(),
        )
        .unwrap();
        let xml = frag.get_string(&txn);
        assert!(xml.contains("Title"), "got: {xml}");
        assert!(xml.contains("Body with"), "got: {xml}");
    }
}
