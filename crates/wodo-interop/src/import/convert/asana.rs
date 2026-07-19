//! Asana → `SpaceExport` v2 converter.
//!
//! Pure, DB-free. Maps one Asana project (REST payloads, assembled by
//! [`crate::import::asana_fetch`]) onto Wodo's [`SpaceExport`], the exact
//! shape [`crate::import::build_space_from_export`] consumes. Mirrors the
//! sibling Jira/Linear/Trello converters: a kind-scoped deterministic UUIDv5
//! helper makes every cross-reference resolve to the same Wodo id on re-runs.
//!
//! Asana specifics:
//! - Sections become the Status label, in board order. Completion is a
//!   per-task flag orthogonal to sections, so: section names matching the
//!   completion heuristic become completion states, and completed tasks whose
//!   section is NOT a completion state (subtasks have no section at all) are
//!   assigned a synthesized "Completed" value — completion must survive.
//! - Tags collapse into one "Tags" label, first-wins + warning.
//! - Enum/multi-enum custom fields become their own labels (multi-enum keeps
//!   the first selection + warning); other field types drop with an aggregate
//!   warning per field.
//! - `resource_subtype == "milestone"` tasks become Wodo milestones (deadline
//!   = due date); their comments/attachments drop with counts.
//! - `dependencies` become `blocked_by`; out-of-scope targets drop + warn.
//! - Rich text (`html_notes` / story `html_text`) converts via the
//!   [`super::asana_html`] walker; inline `<img data-asana-gid>` references
//!   resolve against the task's own attachment manifest by gid.
//! - `attachment_urls` values are **Asana attachment gids**, not URLs: Asana
//!   `download_url`s expire in ~2 minutes, so the fetcher re-resolves each
//!   one immediately before downloading.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use serde::Deserialize;
use uuid::Uuid;
use yrs::{Doc, ReadTxn, StateVector, Transact, WriteTxn};

use crate::export::types::{
    ExportAttachment, ExportComment, ExportItem, ExportMilestoneDef, ExportMilestones,
    ExportSpaceMetadata, ExportUser, SpaceExport,
};
use crate::import::convert::asana_html::html_to_markdown;
use crate::markdown::write_markdown_to_fragment;
use crate::template::types::{
    TemplateLabelDef, TemplateLabelValue, TemplateLabels, TemplateViewDef, TemplateViews,
};

/// Fixed namespace for all v5 ids minted by this converter ("Asana_wodo_cnvt").
const NS_ASANA: Uuid = Uuid::from_u128(0x4173616e615f776f646f5f636e767431u128);

// =============================================================================
// Input model (serde structs matching the Asana REST payloads)
// =============================================================================

/// A bare `{ gid }` reference (parents, dependencies, membership projects…).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaRef {
    #[serde(default)]
    pub gid: String,
}

/// A `{ gid, name }` reference (assignee, story author, project member).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaNamedRef {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
}

/// Project metadata (`GET /projects/{gid}`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaProject {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub html_notes: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub members: Vec<AsanaNamedRef>,
}

/// A section (`GET /projects/{gid}/sections`, returned in board/list order).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaSection {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
}

/// One enum option of an enum/multi-enum custom field, in definition order.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaEnumOption {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// A custom-field definition, as embedded in a project's
/// `custom_field_settings` (definition order = project settings order).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaCustomFieldDef {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
    /// "enum" | "multi_enum" | "number" | "text" | "date" | "people" | …
    #[serde(default)]
    pub resource_subtype: String,
    #[serde(default)]
    pub enum_options: Vec<AsanaEnumOption>,
}

/// One `GET /projects/{gid}/custom_field_settings` entry.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaCustomFieldSetting {
    #[serde(default)]
    pub custom_field: AsanaCustomFieldDef,
}

/// A task's value for one custom field. The `gid` equals the definition gid.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaCustomFieldValue {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub resource_subtype: String,
    #[serde(default)]
    pub enum_value: Option<AsanaEnumOption>,
    #[serde(default)]
    pub multi_enum_values: Vec<AsanaEnumOption>,
    #[serde(default)]
    pub number_value: Option<f64>,
    #[serde(default)]
    pub text_value: Option<String>,
    #[serde(default)]
    pub date_value: Option<serde_json::Value>,
    #[serde(default)]
    pub display_value: Option<String>,
}

impl AsanaCustomFieldValue {
    /// Whether the task actually holds a value for this field (drives the
    /// dropped-value counts for unmapped field types).
    fn has_value(&self) -> bool {
        self.enum_value.is_some()
            || !self.multi_enum_values.is_empty()
            || self.number_value.is_some()
            || self.text_value.as_deref().is_some_and(|t| !t.is_empty())
            || self.date_value.is_some()
            || self.display_value.as_deref().is_some_and(|t| !t.is_empty())
    }
}

/// A task's membership in a project (which section it sits in there).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaMembership {
    #[serde(default)]
    pub project: AsanaRef,
    #[serde(default)]
    pub section: Option<AsanaRef>,
}

/// A tag reference as embedded on a task (workspace-level object).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaTagRef {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
}

/// A task (`GET /tasks?project=…` / `GET /tasks/{gid}/subtasks`), with the
/// exact `opt_fields` the fetcher requests.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaTask {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
    /// "default_task" | "milestone" | "approval" | "custom".
    #[serde(default)]
    pub resource_subtype: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub html_notes: String,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub completed_at: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub created_by: Option<AsanaRef>,
    #[serde(default)]
    pub modified_at: Option<String>,
    #[serde(default)]
    pub due_on: Option<String>,
    #[serde(default)]
    pub due_at: Option<String>,
    #[serde(default)]
    pub start_on: Option<String>,
    #[serde(default)]
    pub start_at: Option<String>,
    #[serde(default)]
    pub assignee: Option<AsanaNamedRef>,
    #[serde(default)]
    pub parent: Option<AsanaRef>,
    #[serde(default)]
    pub memberships: Vec<AsanaMembership>,
    #[serde(default)]
    pub tags: Vec<AsanaTagRef>,
    #[serde(default)]
    pub custom_fields: Vec<AsanaCustomFieldValue>,
    #[serde(default)]
    pub dependencies: Vec<AsanaRef>,
    #[serde(default)]
    pub num_subtasks: i64,
}

/// A story (`GET /tasks/{gid}/stories`); only `comment_added` maps.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaStory {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub resource_subtype: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub created_by: Option<AsanaNamedRef>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub html_text: String,
}

/// An attachment (`GET /attachments?parent=…`). Only `host == "asana"` is an
/// uploaded file; other hosts are links to third-party services.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaAttachment {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
    /// "asana" | "dropbox" | "gdrive" | "onedrive" | "box" | "vimeo" | "external".
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub size: Option<i64>,
    #[serde(default)]
    pub download_url: Option<String>,
    #[serde(default)]
    pub permanent_url: Option<String>,
    #[serde(default)]
    pub view_url: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
}

/// A workspace user (`GET /users/{gid}`) — emails are visible to workspace
/// members, so the import mapping ladder gets real matches.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AsanaUser {
    #[serde(default)]
    pub gid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: Option<String>,
}

/// Everything the fetcher assembles for one project — the converter's input.
/// `tasks` is in display order: project order, each task's subtasks directly
/// after it (the fetcher's DFS).
#[derive(Debug, Clone, Default)]
pub struct AsanaProjectData {
    pub project: AsanaProject,
    pub sections: Vec<AsanaSection>,
    pub custom_field_settings: Vec<AsanaCustomFieldSetting>,
    pub tasks: Vec<AsanaTask>,
    pub stories_by_task: HashMap<String, Vec<AsanaStory>>,
    pub attachments_by_task: HashMap<String, Vec<AsanaAttachment>>,
    pub users: Vec<AsanaUser>,
}

/// Output of the pure converter. Mirrors `JiraConversion`/`TrelloConversion`,
/// except `attachment_urls` values are **Asana attachment gids** (the fetcher
/// re-resolves each into a fresh, short-lived `download_url` at download time).
#[derive(Debug, Clone)]
pub struct AsanaConversion {
    pub export: SpaceExport,
    pub warnings: Vec<String>,
    /// `minted attachment id → Asana attachment gid`.
    pub attachment_urls: HashMap<String, String>,
}

// =============================================================================
// Deterministic ids & small pure helpers
// =============================================================================

/// Stable v5 UUID string from any Asana gid, scoped by a kind prefix.
fn det_id(kind: &str, asana_gid: &str) -> String {
    Uuid::new_v5(&NS_ASANA, format!("{kind}:{asana_gid}").as_bytes()).to_string()
}

/// Whether a section name reads as a completion state (the Trello heuristic —
/// Asana sections carry no status semantics either).
fn is_completion_name(name: &str) -> bool {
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

/// Asana's color palette → Wodo hex. Covers both the tag palette
/// (`dark-*`/`light-*` prefixed) and the enum-option palette (compound names
/// like `yellow-orange`, `hot-pink`); unknown/absent colors go gray.
fn asana_color_hex(color: Option<&str>) -> String {
    let c = color.unwrap_or("");
    let base = c
        .strip_prefix("dark-")
        .or_else(|| c.strip_prefix("light-"))
        .unwrap_or(c);
    match base {
        "green" | "yellow-green" => "#22C55E",
        "yellow" => "#EAB308",
        "orange" | "yellow-orange" => "#F97316",
        "red" => "#EF4444",
        "purple" => "#A855F7",
        "indigo" => "#6366F1",
        "blue" => "#3B82F6",
        "aqua" => "#06B6D4",
        "teal" | "blue-green" => "#14B8A6",
        "pink" | "hot-pink" => "#EC4899",
        "magenta" => "#D946EF",
        "brown" => "#92400E",
        _ => "#6B7280", // warm-gray / cool-gray / none / unknown
    }
    .to_string()
}

/// "YYYY-MM-DD" from an ISO datetime ("2026-07-20T17:00:00.000Z").
fn date_part(dt: &str) -> String {
    dt.split('T').next().unwrap_or(dt).to_string()
}

/// A task's due/start date: the date field wins; the datetime variant is
/// truncated to its date (time-of-day has no Wodo home).
fn task_date(date: &Option<String>, datetime: &Option<String>) -> Option<String> {
    date.clone()
        .filter(|d| !d.is_empty())
        .or_else(|| datetime.as_deref().filter(|d| !d.is_empty()).map(date_part))
}

/// Guess a MIME type from a filename extension (Asana's API reports none).
fn guess_content_type(filename: &str) -> String {
    let ext = filename.rsplit('.').next().unwrap_or("").to_lowercase();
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

fn slugify(name: &str) -> String {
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

/// Encode markdown as the base64 Yjs rich-text blob (`*_yjs` fields). Returns
/// `None` for empty/whitespace input.
fn markdown_to_content_yjs(markdown: &str) -> Option<String> {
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

/// The section a task occupies **in this project** (tasks can be multi-homed;
/// subtasks have no membership at all).
fn section_gid_in_project<'t>(task: &'t AsanaTask, project_gid: &str) -> Option<&'t str> {
    task.memberships
        .iter()
        .find(|m| m.project.gid == project_gid)
        .and_then(|m| m.section.as_ref())
        .map(|s| s.gid.as_str())
        .filter(|g| !g.is_empty())
}

// =============================================================================
// Entry point
// =============================================================================

/// Convert an assembled Asana project into a [`SpaceExport`] plus warnings and
/// the attachment-gid map.
pub fn asana_to_space_export(src: &AsanaProjectData) -> AsanaConversion {
    let mut warnings: Vec<String> = Vec::new();
    let mut attachments: Vec<ExportAttachment> = Vec::new();
    let mut attachment_urls: HashMap<String, String> = HashMap::new();

    let space_id = det_id("space", &src.project.gid);
    let space_name = if src.project.name.is_empty() {
        "Asana project".to_string()
    } else {
        src.project.name.clone()
    };
    let now = chrono::Utc::now().to_rfc3339();

    // ── Users (emails included — the mapping ladder gets real matches) ────────
    let mut users_sorted = src.users.clone();
    users_sorted.sort_by(|a, b| a.gid.cmp(&b.gid));
    users_sorted.dedup_by(|a, b| a.gid == b.gid);
    let users: Vec<ExportUser> = users_sorted
        .iter()
        .map(|u| ExportUser {
            id: det_id("user", &u.gid),
            display_name: if u.name.is_empty() {
                "Unknown user".to_string()
            } else {
                u.name.clone()
            },
            email: u.email.clone().filter(|e| !e.is_empty()),
        })
        .collect();
    let user_name_by_gid: HashMap<&str, &str> = users_sorted
        .iter()
        .map(|u| (u.gid.as_str(), u.name.as_str()))
        .collect();
    let provenance_user = users
        .first()
        .map(|u| u.id.clone())
        .unwrap_or_else(|| Uuid::nil().to_string());

    let space = ExportSpaceMetadata {
        id: space_id.clone(),
        name: space_name.clone(),
        slug: slugify(&space_name),
        region: "eu".to_string(),
        short_id_prefix: Some("A".to_string()),
        short_id_visible: true,
        created_at: src
            .project
            .created_at
            .clone()
            .unwrap_or_else(|| now.clone()),
    };

    // ── Which tasks are milestones (they leave the item stream entirely) ──────
    let milestone_gids: HashSet<&str> = src
        .tasks
        .iter()
        .filter(|t| t.resource_subtype == "milestone")
        .map(|t| t.gid.as_str())
        .collect();
    let task_gids: HashSet<&str> = src.tasks.iter().map(|t| t.gid.as_str()).collect();

    // ── Labels: Status (sections) + Tags + enum custom fields ─────────────────
    let label_build = build_labels(src, &milestone_gids, &mut warnings);

    // ── Milestones: milestone-subtype tasks, in task order ────────────────────
    let mut milestones_order: Vec<String> = Vec::new();
    let mut milestone_defs: HashMap<String, ExportMilestoneDef> = HashMap::new();
    let mut milestone_comments = 0usize;
    let mut milestone_attachments = 0usize;
    for task in src
        .tasks
        .iter()
        .filter(|t| t.resource_subtype == "milestone")
    {
        let id = det_id("milestone", &task.gid);
        milestones_order.push(id.clone());
        milestone_defs.insert(
            id.clone(),
            ExportMilestoneDef {
                id,
                name: task.name.clone(),
                description: Some(task.notes.clone()).filter(|n| !n.trim().is_empty()),
                deadline: task_date(&task.due_on, &task.due_at),
                deprecated: false,
            },
        );
        milestone_comments += src
            .stories_by_task
            .get(&task.gid)
            .map(|s| {
                s.iter()
                    .filter(|st| st.resource_subtype == "comment_added")
                    .count()
            })
            .unwrap_or(0);
        milestone_attachments += src
            .attachments_by_task
            .get(&task.gid)
            .map(|a| a.iter().filter(|at| at.host == "asana").count())
            .unwrap_or(0);
    }

    // ── Items: tasks in display order (project order, subtasks after parent) ──
    let mut items: Vec<ExportItem> = Vec::with_capacity(src.tasks.len());
    let mut short_id: i64 = 0;
    let mut moved_to_completed = 0usize;
    let mut incomplete_in_done: HashMap<String, usize> = HashMap::new();
    let mut approval_count = 0usize;
    let mut multi_enum_first_wins: HashMap<String, usize> = HashMap::new();
    let mut milestone_parent_drops = 0usize;
    let mut dropped_dependencies = 0usize;
    let mut dropped_images = 0usize;

    for task in src
        .tasks
        .iter()
        .filter(|t| t.resource_subtype != "milestone")
    {
        short_id += 1;
        let item_id = det_id("item", &task.gid);
        if task.resource_subtype == "approval" {
            approval_count += 1;
        }

        // ── Status: the section value, unless completion must be synthesized ──
        let mut labels: HashMap<String, String> = HashMap::new();
        let section = section_gid_in_project(task, &src.project.gid);
        let section_is_completion =
            section.is_some_and(|s| label_build.completion_sections.contains(s));
        if task.completed && !section_is_completion {
            if let Some(value_id) = &label_build.synthesized_completed_value {
                labels.insert(label_build.status_label_id.clone(), value_id.clone());
                moved_to_completed += 1;
            }
        } else if let Some(value_id) =
            section.and_then(|s| label_build.status_value_by_section.get(s))
        {
            labels.insert(label_build.status_label_id.clone(), value_id.clone());
        }
        if !task.completed && section_is_completion {
            if let Some(name) = section.and_then(|s| label_build.section_name_by_gid.get(s)) {
                *incomplete_in_done.entry(name.clone()).or_default() += 1;
            }
        }

        // ── Tags → "Tags", first-wins + warning ────────────────────────────────
        let resolvable: Vec<&AsanaTagRef> = task
            .tags
            .iter()
            .filter(|t| label_build.tag_value_by_gid.contains_key(t.gid.as_str()))
            .collect();
        if let Some(first) = resolvable.first() {
            labels.insert(
                label_build.tags_label_id.clone(),
                label_build.tag_value_by_gid[first.gid.as_str()].clone(),
            );
            if resolvable.len() > 1 {
                warnings.push(format!(
                    "task {} had {} tags; Tags keeps only the first ({} dropped)",
                    short_id,
                    resolvable.len(),
                    resolvable.len() - 1
                ));
            }
        }

        // ── Enum / multi-enum custom-field values ──────────────────────────────
        for cfv in &task.custom_fields {
            let Some((label_id, value_by_option)) =
                label_build.custom_label_by_field.get(cfv.gid.as_str())
            else {
                continue;
            };
            let option_gid = match cfv.resource_subtype.as_str() {
                "enum" => cfv.enum_value.as_ref().map(|o| o.gid.as_str()),
                "multi_enum" => {
                    if cfv.multi_enum_values.len() > 1 {
                        *multi_enum_first_wins.entry(cfv.name.clone()).or_default() += 1;
                    }
                    cfv.multi_enum_values.first().map(|o| o.gid.as_str())
                }
                _ => None,
            };
            if let Some(value_id) = option_gid.and_then(|g| value_by_option.get(g)) {
                labels.insert(label_id.clone(), value_id.clone());
            }
        }

        // ── Description: html_notes (inline img rewrite) + Links section ───────
        let task_attachments = src
            .attachments_by_task
            .get(&task.gid)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let image_urls = inline_image_map(task_attachments, &space_id);
        let mut sections_md: Vec<String> = Vec::new();
        if !task.html_notes.trim().is_empty() {
            let conv = html_to_markdown(&task.html_notes, &image_urls);
            dropped_images += conv.dropped_images;
            if !conv.markdown.is_empty() {
                sections_md.push(conv.markdown);
            }
        } else if !task.notes.trim().is_empty() {
            sections_md.push(task.notes.clone());
        }
        let links: Vec<&AsanaAttachment> = task_attachments
            .iter()
            .filter(|a| a.host != "asana")
            .filter(|a| link_url(a).is_some())
            .collect();
        if !links.is_empty() {
            let mut s = String::from("**Links**\n");
            for l in &links {
                let url = link_url(l).unwrap_or_default();
                let name = if l.name.is_empty() || l.name == url {
                    url.clone()
                } else {
                    l.name.clone()
                };
                s.push_str(&format!("\n- [{name}]({url})"));
            }
            sections_md.push(s);
        }
        let full_md = sections_md.join("\n\n");
        let (description_yjs, description_text) = if full_md.trim().is_empty() {
            (None, None)
        } else {
            (markdown_to_content_yjs(&full_md), Some(full_md))
        };

        // ── Uploaded attachments → manifest + gid map ──────────────────────────
        for att in task_attachments.iter().filter(|a| a.host == "asana") {
            mint_attachment(att, &provenance_user, &now, &mut attachments);
            attachment_urls.insert(det_id("attachment", &att.gid), att.gid.clone());
        }

        // ── Parent: subtasks; a milestone parent has no item to anchor to ──────
        let parent_id = match task.parent.as_ref().map(|p| p.gid.as_str()) {
            Some(p) if milestone_gids.contains(p) => {
                milestone_parent_drops += 1;
                None
            }
            Some(p) if task_gids.contains(p) => Some(det_id("item", p)),
            _ => None,
        };

        // ── Dependencies → blocked_by (in-scope, non-milestone only) ───────────
        let mut blocked_by: Vec<String> = Vec::new();
        for dep in &task.dependencies {
            let g = dep.gid.as_str();
            if task_gids.contains(g) && !milestone_gids.contains(g) {
                blocked_by.push(det_id("item", g));
            } else if !g.is_empty() {
                dropped_dependencies += 1;
            }
        }

        // ── Comments: comment_added stories, chronological (API order) ─────────
        let mut comments: Vec<ExportComment> = Vec::new();
        for story in src
            .stories_by_task
            .get(&task.gid)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter(|s| s.resource_subtype == "comment_added")
        {
            let author = story.created_by.as_ref().filter(|u| !u.gid.is_empty());
            let author_id = author
                .map(|u| det_id("user", &u.gid))
                .unwrap_or_else(|| Uuid::nil().to_string());
            let author_name = author
                .map(|u| {
                    if u.name.is_empty() {
                        user_name_by_gid
                            .get(u.gid.as_str())
                            .map(|n| n.to_string())
                            .unwrap_or_default()
                    } else {
                        u.name.clone()
                    }
                })
                .filter(|n| !n.is_empty());
            let content_yjs = if !story.html_text.trim().is_empty() {
                let conv = html_to_markdown(&story.html_text, &image_urls);
                dropped_images += conv.dropped_images;
                markdown_to_content_yjs(&conv.markdown)
            } else {
                markdown_to_content_yjs(&story.text)
            };
            comments.push(ExportComment {
                id: det_id("comment", &story.gid),
                author_id,
                author_name,
                content_text: Some(story.text.clone()).filter(|t| !t.trim().is_empty()),
                content_yjs,
                created_at: story.created_at.clone(),
                edited_at: None, // Asana exposes no edit timestamp on stories
                deleted: false,
                deleted_at: None,
                parent_id: None, // Asana comments are flat
                reactions: HashMap::new(),
            });
        }

        items.push(ExportItem {
            id: item_id,
            short_id: Some(short_id),
            title: task.name.clone(),
            description_text,
            description_yjs,
            labels,
            assignee_user_ids: task
                .assignee
                .as_ref()
                .filter(|a| !a.gid.is_empty())
                .map(|a| vec![det_id("user", &a.gid)])
                .unwrap_or_default(),
            assignee_team_ids: Vec::new(),
            due_date: task_date(&task.due_on, &task.due_at),
            start_date: task_date(&task.start_on, &task.start_at),
            milestone_id: None,
            cycle_id: None,
            parent_id,
            blocked_by,
            duplicate_of: None,
            archived: false, // Asana has no per-task archive in project scope
            deep_archived: false,
            created_at: task.created_at.clone(),
            created_by: task
                .created_by
                .as_ref()
                .filter(|c| !c.gid.is_empty())
                .map(|c| det_id("user", &c.gid)),
            updated_at: task.modified_at.clone(),
            archived_at: None,
            completion_prompt: None,
            completion_note_text: None,
            completion_note_yjs: None,
            comments,
        });
    }

    // ── Aggregate warnings ─────────────────────────────────────────────────────
    if moved_to_completed > 0 {
        warnings.push(format!(
            "{moved_to_completed} completed task(s) were assigned the synthesized 'Completed' status (their Asana section is not a completion state)"
        ));
    }
    let mut done_sections: Vec<(String, usize)> = incomplete_in_done.into_iter().collect();
    done_sections.sort();
    for (name, n) in done_sections {
        warnings.push(format!(
            "{n} incomplete task(s) are in section '{name}', which maps to a completion state"
        ));
    }
    if approval_count > 0 {
        warnings.push(format!(
            "{approval_count} approval task(s) imported as regular items (approval status becomes completion)"
        ));
    }
    let mut multi_enum: Vec<(String, usize)> = multi_enum_first_wins.into_iter().collect();
    multi_enum.sort();
    for (name, n) in multi_enum {
        warnings.push(format!(
            "{n} task(s) had multiple values for custom field '{name}'; only the first was kept"
        ));
    }
    if milestone_comments > 0 {
        warnings.push(format!(
            "{milestone_comments} comment(s) on milestone task(s) were dropped (Wodo milestones hold no content)"
        ));
    }
    if milestone_attachments > 0 {
        warnings.push(format!(
            "{milestone_attachments} attachment(s) on milestone task(s) were dropped"
        ));
    }
    if milestone_parent_drops > 0 {
        warnings.push(format!(
            "{milestone_parent_drops} subtask(s) of milestone tasks were imported as top-level items"
        ));
    }
    if dropped_dependencies > 0 {
        warnings.push(format!(
            "{dropped_dependencies} dependency link(s) referenced tasks outside the import and were dropped"
        ));
    }
    if dropped_images > 0 {
        warnings.push(format!(
            "{dropped_images} inline image(s) referenced a deleted or foreign attachment and were dropped"
        ));
    }

    // ── Views ──────────────────────────────────────────────────────────────────
    let views = build_views(&label_build.status_label_id);

    // ── Overview: the project description ─────────────────────────────────────
    let (overview_text, overview_yjs) = if src.project.html_notes.trim().is_empty() {
        if src.project.notes.trim().is_empty() {
            (None, None)
        } else {
            (
                Some(src.project.notes.clone()),
                markdown_to_content_yjs(&src.project.notes),
            )
        }
    } else {
        let conv = html_to_markdown(&src.project.html_notes, &HashMap::new());
        (
            Some(src.project.notes.clone()).filter(|n| !n.trim().is_empty()),
            markdown_to_content_yjs(&conv.markdown),
        )
    };

    let export = SpaceExport {
        format: "wodo-space-export-v2".to_string(),
        exported_at: now,
        space,
        labels: label_build.labels,
        milestones: ExportMilestones {
            order: milestones_order,
            definitions: milestone_defs,
        },
        cycle_config: None,
        cycles: Vec::new(),
        archive_config: None,
        views,
        items,
        documents: Vec::new(),
        attachments,
        users,
        teams: Vec::new(),
        overview_text,
        overview_yjs,
    };

    AsanaConversion {
        export,
        warnings,
        attachment_urls,
    }
}

// =============================================================================
// Description assembly helpers
// =============================================================================

/// The task's inline-image rewrite map: Asana attachment gid → Wodo route.
fn inline_image_map(
    task_attachments: &[AsanaAttachment],
    space_id: &str,
) -> HashMap<String, String> {
    task_attachments
        .iter()
        .filter(|a| a.host == "asana")
        .map(|a| {
            let att_id = det_id("attachment", &a.gid);
            (
                a.gid.clone(),
                format!("/api/spaces/{space_id}/attachments/{att_id}"),
            )
        })
        .collect()
}

/// The best URL for a link-type (non-asana-hosted) attachment.
fn link_url(att: &AsanaAttachment) -> Option<String> {
    [&att.view_url, &att.permanent_url, &att.download_url]
        .into_iter()
        .find_map(|u| u.clone().filter(|s| !s.is_empty()))
}

/// Mint an `ExportAttachment` for an asana-hosted upload. The API exposes no
/// uploader, so provenance falls to the first user; no MIME either, so it is
/// guessed from the filename. `size` is only present for `host == "asana"`
/// and the fetcher backfills real byte counts after download anyway.
fn mint_attachment(
    att: &AsanaAttachment,
    provenance_user: &str,
    now: &str,
    attachments: &mut Vec<ExportAttachment>,
) {
    let filename = if att.name.is_empty() {
        "attachment".to_string()
    } else {
        att.name.clone()
    };
    let content_type = guess_content_type(&filename);
    attachments.push(ExportAttachment {
        id: det_id("attachment", &att.gid),
        filename,
        content_type,
        size_bytes: att.size.unwrap_or(0),
        uploaded_by: provenance_user.to_string(),
        uploaded_at: att.created_at.clone().unwrap_or_else(|| now.to_string()),
        document_id: None,
        orphaned: false,
    });
}

// =============================================================================
// Label building
// =============================================================================

struct LabelBuild {
    labels: TemplateLabels,
    status_label_id: String,
    status_value_by_section: HashMap<String, String>, // section gid → value id
    section_name_by_gid: HashMap<String, String>,
    /// Section gids whose Status value is a completion state.
    completion_sections: HashSet<String>,
    /// The appended "Completed" value, present only when some completed task
    /// needs a home outside a completion-named section.
    synthesized_completed_value: Option<String>,
    tags_label_id: String,
    tag_value_by_gid: HashMap<String, String>, // asana tag gid → value id
    /// custom field gid → (label id, enum option gid → value id).
    custom_label_by_field: HashMap<String, (String, HashMap<String, String>)>,
}

fn build_labels(
    src: &AsanaProjectData,
    milestone_gids: &HashSet<&str>,
    warnings: &mut Vec<String>,
) -> LabelBuild {
    let mut order: Vec<String> = Vec::new();
    let mut definitions: HashMap<String, TemplateLabelDef> = HashMap::new();

    // ── Status: sections in board order (+ maybe a synthesized Completed) ─────
    let status_label_id = det_id("label", "status");
    let mut status_value_by_section: HashMap<String, String> = HashMap::new();
    let mut section_name_by_gid: HashMap<String, String> = HashMap::new();
    let mut completion_sections: HashSet<String> = HashSet::new();
    let mut synthesized_completed_value: Option<String> = None;
    {
        let mut values_order = Vec::new();
        let mut values = HashMap::new();
        for section in &src.sections {
            let value_id = det_id("status_value", &section.gid);
            let completion = is_completion_name(&section.name);
            if completion {
                completion_sections.insert(section.gid.clone());
            }
            values_order.push(value_id.clone());
            values.insert(
                value_id.clone(),
                TemplateLabelValue {
                    id: value_id.clone(),
                    name: section.name.clone(),
                    color: if completion {
                        "#22C55E".to_string()
                    } else {
                        "#6B7280".to_string()
                    },
                    is_completion_state: completion,
                    ..Default::default()
                },
            );
            status_value_by_section.insert(section.gid.clone(), value_id);
            section_name_by_gid.insert(section.gid.clone(), section.name.clone());
        }

        // Completion is a per-task flag in Asana: completed tasks outside a
        // completion-named section (subtasks have no section at all) need a
        // completion state to land in, or their done-ness is lost.
        let needs_synthesized = src
            .tasks
            .iter()
            .filter(|t| !milestone_gids.contains(t.gid.as_str()))
            .filter(|t| t.completed)
            .any(|t| {
                section_gid_in_project(t, &src.project.gid)
                    .is_none_or(|s| !completion_sections.contains(s))
            });
        if needs_synthesized {
            let value_id = det_id("status_value", "synthesized-completed");
            values_order.push(value_id.clone());
            values.insert(
                value_id.clone(),
                TemplateLabelValue {
                    id: value_id.clone(),
                    name: "Completed".to_string(),
                    color: "#22C55E".to_string(),
                    is_completion_state: true,
                    ..Default::default()
                },
            );
            synthesized_completed_value = Some(value_id);
        }

        if !values_order.is_empty() {
            if completion_sections.is_empty() && synthesized_completed_value.is_none() {
                warnings.push(
                    "no section name looked like a completion state; edit the Status label after import to mark one"
                        .to_string(),
                );
            }
            order.push(status_label_id.clone());
            definitions.insert(
                status_label_id.clone(),
                TemplateLabelDef {
                    id: status_label_id.clone(),
                    name: "Status".to_string(),
                    icon: "circle".to_string(),
                    values_order,
                    values,
                    ..Default::default()
                },
            );
        }
    }

    // ── "Tags": every tag actually used, name order (no palette order exists) ─
    let tags_label_id = det_id("label", "tags");
    let mut tag_value_by_gid: HashMap<String, String> = HashMap::new();
    {
        let mut seen: HashMap<&str, &AsanaTagRef> = HashMap::new();
        for task in &src.tasks {
            for tag in &task.tags {
                if !tag.gid.is_empty() {
                    seen.entry(tag.gid.as_str()).or_insert(tag);
                }
            }
        }
        let mut used: Vec<&AsanaTagRef> = seen.into_values().collect();
        used.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.gid.cmp(&b.gid))
        });
        let mut values_order = Vec::new();
        let mut values = HashMap::new();
        for tag in used {
            let value_id = det_id("tag_value", &tag.gid);
            values_order.push(value_id.clone());
            values.insert(
                value_id.clone(),
                TemplateLabelValue {
                    id: value_id.clone(),
                    name: if tag.name.is_empty() {
                        "Unnamed".to_string()
                    } else {
                        tag.name.clone()
                    },
                    color: asana_color_hex(tag.color.as_deref()),
                    ..Default::default()
                },
            );
            tag_value_by_gid.insert(tag.gid.clone(), value_id);
        }
        if !values_order.is_empty() {
            order.push(tags_label_id.clone());
            definitions.insert(
                tags_label_id.clone(),
                TemplateLabelDef {
                    id: tags_label_id.clone(),
                    name: "Tags".to_string(),
                    icon: "tag".to_string(),
                    values_order,
                    values,
                    ..Default::default()
                },
            );
        }
    }

    // ── Enum / multi-enum custom fields → one label each; others warned ───────
    let mut custom_label_by_field: HashMap<String, (String, HashMap<String, String>)> =
        HashMap::new();
    for setting in &src.custom_field_settings {
        let field = &setting.custom_field;
        let is_enum = matches!(field.resource_subtype.as_str(), "enum" | "multi_enum");
        if is_enum && !field.enum_options.is_empty() {
            let label_id = det_id("label", &format!("customfield:{}", field.gid));
            let mut values_order = Vec::new();
            let mut values = HashMap::new();
            let mut value_by_option: HashMap<String, String> = HashMap::new();
            for opt in &field.enum_options {
                let value_id = det_id("cf_value", &opt.gid);
                values_order.push(value_id.clone());
                values.insert(
                    value_id.clone(),
                    TemplateLabelValue {
                        id: value_id.clone(),
                        name: opt.name.clone(),
                        color: asana_color_hex(opt.color.as_deref()),
                        // Disabled ("trashed") options may still be referenced
                        // by task values — keep them, out of the picker.
                        deprecated: !opt.enabled,
                        ..Default::default()
                    },
                );
                value_by_option.insert(opt.gid.clone(), value_id);
            }
            order.push(label_id.clone());
            definitions.insert(
                label_id.clone(),
                TemplateLabelDef {
                    id: label_id.clone(),
                    name: field.name.clone(),
                    icon: "tag".to_string(),
                    values_order,
                    values,
                    ..Default::default()
                },
            );
            custom_label_by_field.insert(field.gid.clone(), (label_id, value_by_option));
        } else {
            // Count task values actually lost for this field.
            let n = src
                .tasks
                .iter()
                .flat_map(|t| t.custom_fields.iter())
                .filter(|cfv| cfv.gid == field.gid && cfv.has_value())
                .count();
            if n > 0 {
                warnings.push(format!(
                    "{n} task value(s) of custom field '{}' ({}) were dropped (no Wodo analog)",
                    field.name, field.resource_subtype
                ));
            }
        }
    }

    let primary_label_id = if definitions.contains_key(&status_label_id) {
        Some(status_label_id.clone())
    } else {
        order.first().cloned()
    };

    LabelBuild {
        labels: TemplateLabels {
            order,
            primary_label_id,
            definitions,
        },
        status_label_id,
        status_value_by_section,
        section_name_by_gid,
        completion_sections,
        synthesized_completed_value,
        tags_label_id,
        tag_value_by_gid,
        custom_label_by_field,
    }
}

// =============================================================================
// Views
// =============================================================================

fn build_views(status_label_id: &str) -> TemplateViews {
    let mut order = Vec::new();
    let mut definitions = HashMap::new();
    let by_status_id = det_id("view", "by-status");
    order.push(by_status_id.clone());
    definitions.insert(
        by_status_id.clone(),
        TemplateViewDef {
            id: by_status_id.clone(),
            name: "By Status".to_string(),
            content_type: "items".to_string(),
            view_type: "board".to_string(),
            column_grouping: Some(status_label_id.to_string()),
            row_grouping: None,
            sort_order: "0".to_string(),
            show_archived: false,
            filters: None,
            zoom_level: None,
        },
    );
    TemplateViews { order, definitions }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::{build_space_from_export, ImportMaps};

    const NEW_SPACE: &str = "bbbbbbbb-0000-0000-0000-000000000002";
    const IMPORTER: &str = "cccccccc-0000-0000-0000-000000000003";

    fn section(gid: &str, name: &str) -> AsanaSection {
        AsanaSection {
            gid: gid.to_string(),
            name: name.to_string(),
        }
    }

    fn user(gid: &str, name: &str, email: Option<&str>) -> AsanaUser {
        AsanaUser {
            gid: gid.to_string(),
            name: name.to_string(),
            email: email.map(String::from),
        }
    }

    fn membership(project: &str, section: &str) -> AsanaMembership {
        AsanaMembership {
            project: AsanaRef {
                gid: project.to_string(),
            },
            section: Some(AsanaRef {
                gid: section.to_string(),
            }),
        }
    }

    fn task(gid: &str, name: &str, section: &str) -> AsanaTask {
        AsanaTask {
            gid: gid.to_string(),
            name: name.to_string(),
            resource_subtype: "default_task".to_string(),
            memberships: if section.is_empty() {
                Vec::new()
            } else {
                vec![membership("p1", section)]
            },
            ..Default::default()
        }
    }

    fn enum_opt(gid: &str, name: &str, color: &str, enabled: bool) -> AsanaEnumOption {
        AsanaEnumOption {
            gid: gid.to_string(),
            name: name.to_string(),
            color: Some(color.to_string()),
            enabled,
        }
    }

    /// A project exercising every mapping branch.
    fn full_project() -> AsanaProjectData {
        // t1: tags (first-wins), enum + multi-enum + text custom fields,
        //     dates, assignee, rich description with an inline image.
        let mut t1 = task("t1", "Fix login crash", "s_todo");
        t1.tags = vec![
            AsanaTagRef {
                gid: "tag_bug".into(),
                name: "Bug".into(),
                color: Some("dark-red".into()),
            },
            AsanaTagRef {
                gid: "tag_urgent".into(),
                name: "Urgent".into(),
                color: Some("light-orange".into()),
            },
        ];
        t1.custom_fields = vec![
            AsanaCustomFieldValue {
                gid: "cf_prio".into(),
                name: "Priority".into(),
                resource_subtype: "enum".into(),
                enum_value: Some(enum_opt("opt_high", "High", "red", true)),
                ..Default::default()
            },
            AsanaCustomFieldValue {
                gid: "cf_platform".into(),
                name: "Platforms".into(),
                resource_subtype: "multi_enum".into(),
                multi_enum_values: vec![
                    enum_opt("opt_ios", "iOS", "blue", true),
                    enum_opt("opt_android", "Android", "green", true),
                ],
                ..Default::default()
            },
            AsanaCustomFieldValue {
                gid: "cf_customer".into(),
                name: "Customer".into(),
                resource_subtype: "text".into(),
                text_value: Some("ACME Corp".into()),
                ..Default::default()
            },
        ];
        t1.due_on = Some("2026-07-20".into());
        t1.start_at = Some("2026-07-10T09:00:00.000Z".into());
        t1.assignee = Some(AsanaNamedRef {
            gid: "u_alice".into(),
            name: "Alice Admin".into(),
        });
        t1.created_at = Some("2026-07-01T10:00:00.000Z".into());
        t1.created_by = Some(AsanaRef {
            gid: "u_bob".into(),
        });
        t1.modified_at = Some("2026-07-08T10:00:00.000Z".into());
        t1.html_notes =
            "<body><h1>Repro</h1>Tap <strong>Login</strong>\n<img data-asana-gid=\"att_png\"/></body>"
                .into();
        t1.notes = "Repro\nTap Login".into();

        // t2: completed in a non-completion section → synthesized Completed;
        //     has a subtask (t2s) and depends on t1; approval subtype.
        let mut t2 = task("t2", "Payment flow", "s_prog");
        t2.completed = true;
        t2.completed_at = Some("2026-07-05T12:00:00.000Z".into());
        t2.num_subtasks = 1;
        t2.dependencies = vec![
            AsanaRef { gid: "t1".into() },
            AsanaRef {
                gid: "t_gone".into(),
            }, // out of scope → dropped
        ];

        // t2s: subtask (no membership), completed → synthesized value too.
        let mut t2s = task("t2s", "Write tests", "");
        t2s.parent = Some(AsanaRef { gid: "t2".into() });
        t2s.completed = true;

        // t3: attachments — one upload (+ inline ref from t1 is foreign to t3),
        //     one gdrive link.
        let mut t3 = task("t3", "Logo refresh", "s_prog");
        t3.html_notes = "<body>Draft: <em>new</em> logo</body>".into();

        // t4: milestone with a comment (dropped + counted) and a subtask (t4s).
        let mut t4 = task("t4", "Ship v1", "s_todo");
        t4.resource_subtype = "milestone".into();
        t4.due_on = Some("2026-08-01".into());
        t4.notes = "The big one".into();

        // t4s: subtask of the milestone → becomes top-level.
        let mut t4s = task("t4s", "Launch checklist", "");
        t4s.parent = Some(AsanaRef { gid: "t4".into() });

        // t5: completed in the "Done" section → keeps the section value.
        let mut t5 = task("t5", "Old task", "s_done");
        t5.completed = true;

        // t6: INCOMPLETE in the "Done" section → counted.
        let t6 = task("t6", "Not actually done", "s_done");

        // t7: approval task.
        let mut t7 = task("t7", "Approve budget", "s_todo");
        t7.resource_subtype = "approval".into();

        let mut stories_by_task: HashMap<String, Vec<AsanaStory>> = HashMap::new();
        stories_by_task.insert(
            "t2".into(),
            vec![
                AsanaStory {
                    gid: "st1".into(),
                    resource_subtype: "comment_added".into(),
                    created_at: Some("2026-07-02T10:00:00.000Z".into()),
                    created_by: Some(AsanaNamedRef {
                        gid: "u_alice".into(),
                        name: "Alice Admin".into(),
                    }),
                    text: "First comment".into(),
                    html_text: "<body>First comment</body>".into(),
                },
                AsanaStory {
                    gid: "st2".into(),
                    resource_subtype: "comment_added".into(),
                    created_at: Some("2026-07-03T10:00:00.000Z".into()),
                    created_by: Some(AsanaNamedRef {
                        gid: "u_bob".into(),
                        name: "Bob Builder".into(),
                    }),
                    text: "Second with bold".into(),
                    html_text: "<body>Second with <strong>bold</strong></body>".into(),
                },
                AsanaStory {
                    gid: "st3".into(),
                    resource_subtype: "assigned".into(), // system story → skipped
                    ..Default::default()
                },
            ],
        );
        stories_by_task.insert(
            "t4".into(),
            vec![AsanaStory {
                gid: "st4".into(),
                resource_subtype: "comment_added".into(),
                text: "On milestone".into(),
                ..Default::default()
            }],
        );

        let mut attachments_by_task: HashMap<String, Vec<AsanaAttachment>> = HashMap::new();
        attachments_by_task.insert(
            "t1".into(),
            vec![AsanaAttachment {
                gid: "att_png".into(),
                name: "tiny.png".into(),
                host: "asana".into(),
                size: Some(70),
                created_at: Some("2026-07-01T11:00:00.000Z".into()),
                ..Default::default()
            }],
        );
        attachments_by_task.insert(
            "t3".into(),
            vec![
                AsanaAttachment {
                    gid: "att_doc".into(),
                    name: "logo-v2.pdf".into(),
                    host: "asana".into(),
                    size: None,
                    created_at: None,
                    ..Default::default()
                },
                AsanaAttachment {
                    gid: "att_gdrive".into(),
                    name: "Brand deck".into(),
                    host: "gdrive".into(),
                    view_url: Some("https://drive.google.com/x".into()),
                    ..Default::default()
                },
            ],
        );

        AsanaProjectData {
            project: AsanaProject {
                gid: "p1".into(),
                name: "Mobile App".into(),
                notes: "Tracks the mobile work.".into(),
                html_notes: "<body>Tracks the <strong>mobile</strong> work.</body>".into(),
                created_at: Some("2026-06-01T00:00:00.000Z".into()),
                members: vec![],
            },
            sections: vec![
                section("s_todo", "To do"),
                section("s_prog", "In progress"),
                section("s_done", "Done"),
            ],
            custom_field_settings: vec![
                AsanaCustomFieldSetting {
                    custom_field: AsanaCustomFieldDef {
                        gid: "cf_prio".into(),
                        name: "Priority".into(),
                        resource_subtype: "enum".into(),
                        enum_options: vec![
                            enum_opt("opt_high", "High", "red", true),
                            enum_opt("opt_low", "Low", "green", true),
                            enum_opt("opt_old", "Legacy", "none", false),
                        ],
                    },
                },
                AsanaCustomFieldSetting {
                    custom_field: AsanaCustomFieldDef {
                        gid: "cf_platform".into(),
                        name: "Platforms".into(),
                        resource_subtype: "multi_enum".into(),
                        enum_options: vec![
                            enum_opt("opt_ios", "iOS", "blue", true),
                            enum_opt("opt_android", "Android", "green", true),
                        ],
                    },
                },
                AsanaCustomFieldSetting {
                    custom_field: AsanaCustomFieldDef {
                        gid: "cf_customer".into(),
                        name: "Customer".into(),
                        resource_subtype: "text".into(),
                        enum_options: vec![],
                    },
                },
            ],
            // DFS display order: t1, t2 (+ its subtask), t3, t4 (milestone),
            // t4s, t5, t6, t7.
            tasks: vec![t1, t2, t2s, t3, t4, t4s, t5, t6, t7],
            stories_by_task,
            attachments_by_task,
            users: vec![
                user("u_alice", "Alice Admin", Some("alice@example.com")),
                user("u_bob", "Bob Builder", None),
            ],
        }
    }

    #[test]
    fn completion_heuristic_and_colors() {
        for name in ["Done", "done", "COMPLETED", "Shipped", "Klaar", "Done ✓"] {
            assert!(is_completion_name(name), "{name} should complete");
        }
        for name in ["Ideas", "To do", "Donezo", "In progress", "Backlog"] {
            assert!(!is_completion_name(name), "{name} should NOT complete");
        }
        assert_eq!(asana_color_hex(Some("dark-red")), "#EF4444");
        assert_eq!(asana_color_hex(Some("light-orange")), "#F97316");
        assert_eq!(asana_color_hex(Some("yellow-orange")), "#F97316");
        assert_eq!(asana_color_hex(Some("hot-pink")), "#EC4899");
        assert_eq!(asana_color_hex(Some("blue-green")), "#14B8A6");
        assert_eq!(asana_color_hex(Some("none")), "#6B7280");
        assert_eq!(asana_color_hex(None), "#6B7280");
    }

    #[test]
    fn status_from_sections_with_synthesized_completed() {
        let conv = asana_to_space_export(&full_project());
        let status = conv
            .export
            .labels
            .definitions
            .get(&det_id("label", "status"))
            .expect("status label");
        let names: Vec<&str> = status
            .values_order
            .iter()
            .map(|v| status.values[v].name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["To do", "In progress", "Done", "Completed"],
            "sections in order + synthesized Completed appended"
        );
        let done = status.values.values().find(|v| v.name == "Done").unwrap();
        assert!(done.is_completion_state);
        let synth = status
            .values
            .get(&det_id("status_value", "synthesized-completed"))
            .expect("synthesized value");
        assert!(synth.is_completion_state);

        let items = &conv.export.items;
        // Completed in a non-completion section → synthesized value.
        let t2 = items.iter().find(|i| i.title == "Payment flow").unwrap();
        assert_eq!(
            t2.labels.get(&det_id("label", "status")),
            Some(&det_id("status_value", "synthesized-completed"))
        );
        // Completed subtask (no section) → synthesized value too.
        let t2s = items.iter().find(|i| i.title == "Write tests").unwrap();
        assert_eq!(
            t2s.labels.get(&det_id("label", "status")),
            Some(&det_id("status_value", "synthesized-completed"))
        );
        // Completed in the Done section → keeps the section value.
        let t5 = items.iter().find(|i| i.title == "Old task").unwrap();
        assert_eq!(
            t5.labels.get(&det_id("label", "status")),
            Some(&det_id("status_value", "s_done"))
        );
        assert!(
            conv.warnings
                .iter()
                .any(|w| w.contains("2 completed task(s) were assigned the synthesized")),
            "warnings: {:?}",
            conv.warnings
        );
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("1 incomplete task(s) are in section 'Done'")));
    }

    #[test]
    fn no_completion_section_warns_when_nothing_synthesized() {
        let mut data = full_project();
        for s in &mut data.sections {
            if s.name == "Done" {
                s.name = "Column C".into();
            }
        }
        // Remove all completed flags so no synthesized value appears either.
        for t in &mut data.tasks {
            t.completed = false;
        }
        let conv = asana_to_space_export(&data);
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("no section name looked like a completion state")));
    }

    #[test]
    fn tags_first_wins_with_warning() {
        let conv = asana_to_space_export(&full_project());
        let tags = conv
            .export
            .labels
            .definitions
            .get(&det_id("label", "tags"))
            .expect("Tags label");
        let names: Vec<&str> = tags
            .values_order
            .iter()
            .map(|v| tags.values[v].name.as_str())
            .collect();
        assert_eq!(names, vec!["Bug", "Urgent"], "name order");
        let t1 = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Fix login crash")
            .unwrap();
        assert_eq!(
            t1.labels.get(&det_id("label", "tags")),
            Some(&det_id("tag_value", "tag_bug")),
            "first tag wins"
        );
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("task 1 had 2 tags; Tags keeps only the first (1 dropped)")));
    }

    #[test]
    fn custom_fields_enum_multienum_and_dropped() {
        let conv = asana_to_space_export(&full_project());
        let t1 = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Fix login crash")
            .unwrap();
        // Enum mapped.
        assert_eq!(
            t1.labels.get(&det_id("label", "customfield:cf_prio")),
            Some(&det_id("cf_value", "opt_high"))
        );
        // Multi-enum keeps the first + aggregate warning.
        assert_eq!(
            t1.labels.get(&det_id("label", "customfield:cf_platform")),
            Some(&det_id("cf_value", "opt_ios"))
        );
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("multiple values for custom field 'Platforms'")));
        // Disabled option → deprecated value, still defined.
        let prio = &conv.export.labels.definitions[&det_id("label", "customfield:cf_prio")];
        let legacy = prio.values.values().find(|v| v.name == "Legacy").unwrap();
        assert!(legacy.deprecated);
        // Text field dropped + warned.
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("custom field 'Customer' (text)")));
        // Enum option colors flow through the palette.
        let high = prio.values.values().find(|v| v.name == "High").unwrap();
        assert_eq!(high.color, "#EF4444");
    }

    #[test]
    fn milestones_from_milestone_tasks_with_content_loss_warnings() {
        let conv = asana_to_space_export(&full_project());
        assert_eq!(conv.export.milestones.order.len(), 1);
        let m = &conv.export.milestones.definitions[&det_id("milestone", "t4")];
        assert_eq!(m.name, "Ship v1");
        assert_eq!(m.deadline.as_deref(), Some("2026-08-01"));
        assert_eq!(m.description.as_deref(), Some("The big one"));
        // Not an item.
        assert!(!conv.export.items.iter().any(|i| i.title == "Ship v1"));
        // Its comment was dropped + counted.
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("1 comment(s) on milestone task(s) were dropped")));
        // Its subtask became top-level + counted.
        let t4s = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Launch checklist")
            .unwrap();
        assert_eq!(t4s.parent_id, None);
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("1 subtask(s) of milestone tasks")));
    }

    #[test]
    fn subtasks_parent_and_dependencies() {
        let conv = asana_to_space_export(&full_project());
        let t2s = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Write tests")
            .unwrap();
        assert_eq!(
            t2s.parent_id.as_deref(),
            Some(det_id("item", "t2").as_str())
        );
        let t2 = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Payment flow")
            .unwrap();
        assert_eq!(t2.blocked_by, vec![det_id("item", "t1")]);
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("1 dependency link(s) referenced tasks outside the import")));
    }

    #[test]
    fn description_html_inline_image_and_links_section() {
        let conv = asana_to_space_export(&full_project());
        let space_id = &conv.export.space.id;
        let t1 = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Fix login crash")
            .unwrap();
        let desc = t1.description_text.as_deref().unwrap();
        assert!(desc.contains("# Repro"), "{desc}");
        assert!(desc.contains("**Login**"), "{desc}");
        let att_id = det_id("attachment", "att_png");
        assert!(
            desc.contains(&format!("![](/api/spaces/{space_id}/attachments/{att_id})")),
            "{desc}"
        );
        assert!(t1.description_yjs.is_some());

        // t3: upload minted, gdrive link → Links section.
        let t3 = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Logo refresh")
            .unwrap();
        let desc3 = t3.description_text.as_deref().unwrap();
        assert!(desc3.contains("Draft: *new* logo"), "{desc3}");
        assert!(desc3.contains("**Links**"), "{desc3}");
        assert!(desc3.contains("- [Brand deck](https://drive.google.com/x)"));
        // gdrive attachment NOT in the manifest.
        assert!(!conv
            .export
            .attachments
            .iter()
            .any(|a| a.id == det_id("attachment", "att_gdrive")));
        let doc = conv
            .export
            .attachments
            .iter()
            .find(|a| a.id == det_id("attachment", "att_doc"))
            .expect("upload minted");
        assert_eq!(doc.content_type, "application/pdf");
        // attachment_urls maps to the Asana gid (fetcher re-resolves).
        assert_eq!(
            conv.attachment_urls.get(&det_id("attachment", "att_png")),
            Some(&"att_png".to_string())
        );
    }

    #[test]
    fn comments_with_authors_and_system_stories_skipped() {
        let conv = asana_to_space_export(&full_project());
        let t2 = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Payment flow")
            .unwrap();
        assert_eq!(t2.comments.len(), 2, "system story skipped");
        assert_eq!(
            t2.comments[0].content_text.as_deref(),
            Some("First comment")
        );
        assert_eq!(t2.comments[0].author_id, det_id("user", "u_alice"));
        assert_eq!(t2.comments[0].author_name.as_deref(), Some("Alice Admin"));
        assert!(t2.comments[1].content_yjs.is_some());
        assert!(t2.comments.iter().all(|c| c.parent_id.is_none()));
    }

    #[test]
    fn item_fields_dates_assignee_provenance_and_short_ids() {
        let conv = asana_to_space_export(&full_project());
        let items = &conv.export.items;
        // Milestone excluded; short ids sequential over the remaining tasks.
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Fix login crash",
                "Payment flow",
                "Write tests",
                "Logo refresh",
                "Launch checklist",
                "Old task",
                "Not actually done",
                "Approve budget",
            ]
        );
        assert_eq!(items[0].short_id, Some(1));
        assert_eq!(items[7].short_id, Some(8));
        let t1 = &items[0];
        assert_eq!(t1.due_date.as_deref(), Some("2026-07-20"));
        assert_eq!(
            t1.start_date.as_deref(),
            Some("2026-07-10"),
            "due_at truncated"
        );
        assert_eq!(t1.assignee_user_ids, vec![det_id("user", "u_alice")]);
        assert_eq!(
            t1.created_by.as_deref(),
            Some(det_id("user", "u_bob").as_str())
        );
        assert_eq!(t1.created_at.as_deref(), Some("2026-07-01T10:00:00.000Z"));
        assert_eq!(t1.updated_at.as_deref(), Some("2026-07-08T10:00:00.000Z"));
        assert!(!t1.archived);
        // Approval task warning.
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("1 approval task(s) imported as regular items")));
    }

    #[test]
    fn space_metadata_users_and_overview() {
        let conv = asana_to_space_export(&full_project());
        let export = &conv.export;
        assert_eq!(export.space.name, "Mobile App");
        assert_eq!(export.space.slug, "mobile-app");
        assert_eq!(export.space.short_id_prefix.as_deref(), Some("A"));
        assert_eq!(export.users.len(), 2);
        let alice = export
            .users
            .iter()
            .find(|u| u.display_name == "Alice Admin")
            .unwrap();
        assert_eq!(alice.email.as_deref(), Some("alice@example.com"));
        assert!(export.overview_yjs.is_some(), "project notes → overview");
        assert_eq!(
            export.overview_text.as_deref(),
            Some("Tracks the mobile work.")
        );
        assert!(export.cycles.is_empty());
        assert_eq!(export.views.order.len(), 1);
    }

    /// The produced export must import cleanly (the round-trip oracle).
    #[test]
    fn export_builds_space_without_warnings_about_structure() {
        let conv = asana_to_space_export(&full_project());
        let mut user_map = HashMap::new();
        user_map.insert(det_id("user", "u_alice"), IMPORTER.to_string());
        user_map.insert(
            det_id("user", "u_bob"),
            "dddddddd-0000-0000-0000-000000000004".to_string(),
        );
        let maps = ImportMaps {
            user_map,
            team_map: HashMap::new(),
        };
        let result = build_space_from_export(&conv.export, NEW_SPACE, IMPORTER, &maps);
        assert_eq!(
            result.max_short_id, 8,
            "short id counter seeds past the highest minted id"
        );
        assert!(
            result.warnings.is_empty(),
            "clean import: {:?}",
            result.warnings
        );
    }
}
