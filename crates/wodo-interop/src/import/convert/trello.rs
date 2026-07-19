//! Trello → `SpaceExport` v2 converter.
//!
//! Pure, DB-free. Maps a Trello board (REST payloads, assembled by
//! [`crate::import::trello_fetch`]) onto Wodo's [`SpaceExport`], the exact
//! shape [`crate::import::build_space_from_export`] consumes. Mirrors the
//! sibling Jira/Linear converters: a kind-scoped deterministic UUIDv5 helper
//! makes every cross-reference resolve to the same Wodo id on re-runs.
//!
//! Trello specifics:
//! - Lists become the Status label, in board order; archived lists become
//!   deprecated values. Completion is a name heuristic (Trello has no status
//!   semantics), warned when nothing matches.
//! - Card labels collapse into one "Label" label, first-wins + warning
//!   (Wodo items hold one value per label key).
//! - Checklists render as Markdown task-list sections in the description;
//!   link attachments (`isUpload: false`) become a trailing Links section.
//! - Dropdown (`list`) custom fields become their own labels; other custom
//!   field types are dropped with an aggregate warning.
//! - Member emails are never available from the API → `ExportUser.email` is
//!   always `None`; assignment survival relies on the import mapping step.
//! - Card/action ids embed their creation time (first 8 hex chars are Unix
//!   seconds) → free `created_at`.

use std::collections::{HashMap, HashSet};

use base64::Engine as _;
use serde::Deserialize;
use uuid::Uuid;
use yrs::{Doc, ReadTxn, StateVector, Transact, WriteTxn};

use crate::export::types::{
    ExportAttachment, ExportComment, ExportItem, ExportMilestones, ExportSpaceMetadata, ExportUser,
    SpaceExport,
};
use crate::markdown::write_markdown_to_fragment;
use crate::template::types::{
    TemplateLabelDef, TemplateLabelValue, TemplateLabels, TemplateViewDef, TemplateViews,
};

/// Fixed namespace for all v5 ids minted by this converter ("Trello_wodo_cnvt").
const NS_TRELLO: Uuid = Uuid::from_u128(0x5472656c6c6f5f776f646f5f636e7674u128);

// =============================================================================
// Input model (serde structs matching the Trello REST payloads)
// =============================================================================

/// Board metadata (`GET /1/boards/{id}?fields=name,desc`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrelloBoard {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub desc: String,
}

/// A list (column). `closed` lists are archived but may still hold cards.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrelloList {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub pos: f64,
    #[serde(default)]
    pub closed: bool,
}

/// A board label. `name` is often empty (color-only labels); `color` can be
/// null ("no color" labels).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrelloLabel {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub color: Option<String>,
}

/// A board member. The REST API never exposes other members' emails.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloMember {
    pub id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub full_name: String,
}

/// One checklist item. `due`/`id_member` are Advanced-Checklist extras.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloCheckItem {
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// "complete" | "incomplete".
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub pos: f64,
    #[serde(default)]
    pub due: Option<String>,
    #[serde(default)]
    pub id_member: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloChecklist {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub pos: f64,
    #[serde(default)]
    pub check_items: Vec<TrelloCheckItem>,
}

/// A card attachment: an uploaded file (`is_upload`) or a bookmark link.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloAttachment {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub bytes: Option<i64>,
    #[serde(default)]
    pub is_upload: bool,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub id_member: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrelloCustomFieldOptionValue {
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrelloCustomFieldOption {
    pub id: String,
    #[serde(default)]
    pub value: TrelloCustomFieldOptionValue,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub pos: f64,
}

/// A board custom-field definition. Only `type == "list"` (dropdown) maps to a
/// Wodo label; text/number/date/checkbox are dropped with a warning.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrelloCustomField {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, rename = "type")]
    pub field_type: String,
    #[serde(default)]
    pub options: Vec<TrelloCustomFieldOption>,
}

/// A card's value for one custom field: dropdowns carry `id_value`, the other
/// types carry a typed `value` object.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloCustomFieldItem {
    #[serde(default)]
    pub id_custom_field: String,
    #[serde(default)]
    pub id_value: Option<String>,
    #[serde(default)]
    pub value: Option<serde_json::Value>,
}

/// A card, with attachments/checklists/customFieldItems inlined by the fetcher.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloCard {
    pub id: String,
    #[serde(default)]
    pub id_short: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub id_list: String,
    #[serde(default)]
    pub id_labels: Vec<String>,
    #[serde(default)]
    pub id_members: Vec<String>,
    #[serde(default)]
    pub due: Option<String>,
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub due_complete: bool,
    #[serde(default)]
    pub closed: bool,
    #[serde(default)]
    pub date_closed: Option<String>,
    #[serde(default)]
    pub date_last_activity: Option<String>,
    #[serde(default)]
    pub pos: f64,
    #[serde(default)]
    pub attachments: Vec<TrelloAttachment>,
    #[serde(default)]
    pub checklists: Vec<TrelloChecklist>,
    #[serde(default)]
    pub custom_field_items: Vec<TrelloCustomFieldItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrelloCardRef {
    #[serde(default)]
    pub id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloCommentData {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub card: Option<TrelloCardRef>,
    #[serde(default)]
    pub date_last_edited: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloActionMember {
    pub id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub full_name: String,
}

/// One `commentCard` action from `GET /1/boards/{id}/actions`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrelloCommentAction {
    pub id: String,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub member_creator: Option<TrelloActionMember>,
    #[serde(default)]
    pub data: TrelloCommentData,
}

/// Everything the fetcher assembles for one board — the converter's input.
#[derive(Debug, Clone, Default)]
pub struct TrelloBoardData {
    pub board: TrelloBoard,
    pub lists: Vec<TrelloList>,
    pub labels: Vec<TrelloLabel>,
    pub members: Vec<TrelloMember>,
    pub custom_fields: Vec<TrelloCustomField>,
    pub cards: Vec<TrelloCard>,
    pub comment_actions: Vec<TrelloCommentAction>,
}

/// Output of the pure converter. Mirrors `JiraConversion`/`LinearConversion`.
#[derive(Debug, Clone)]
pub struct TrelloConversion {
    pub export: SpaceExport,
    pub warnings: Vec<String>,
    /// `attachment id → Trello download URL` (requires the OAuth header).
    pub attachment_urls: HashMap<String, String>,
}

// =============================================================================
// Deterministic ids & small pure helpers
// =============================================================================

/// Stable v5 UUID string from any Trello id, scoped by a kind prefix.
fn det_id(kind: &str, trello_id: &str) -> String {
    Uuid::new_v5(&NS_TRELLO, format!("{kind}:{trello_id}").as_bytes()).to_string()
}

/// Trello ids embed their creation time: the first 8 hex chars are Unix
/// seconds. Returns an RFC3339 timestamp, or `None` for malformed ids.
pub fn created_at_from_id(id: &str) -> Option<String> {
    let hex = id.get(..8)?;
    let secs = u32::from_str_radix(hex, 16).ok()?;
    chrono::DateTime::from_timestamp(secs as i64, 0).map(|dt| dt.to_rfc3339())
}

/// Whether a list name reads as a completion state. Trello has no status
/// semantics, so this heuristic is all we have; a miss is a one-click
/// post-import fix in label settings.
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

/// Trello's fixed label palette → Wodo hex. `_light`/`_dark` variants map to
/// the base color; unknown/absent colors go gray.
fn trello_color_hex(color: Option<&str>) -> String {
    let base = color.unwrap_or("").split('_').next().unwrap_or("");
    match base {
        "green" => "#22C55E",
        "yellow" => "#EAB308",
        "orange" => "#F97316",
        "red" => "#EF4444",
        "purple" => "#A855F7",
        "blue" => "#3B82F6",
        "sky" => "#0EA5E9",
        "lime" => "#84CC16",
        "pink" => "#EC4899",
        "black" => "#1F2937",
        _ => "#6B7280",
    }
    .to_string()
}

/// Trello's UI palette order for label values (base color rank; unknown last).
fn trello_color_rank(color: Option<&str>) -> usize {
    let base = color.unwrap_or("").split('_').next().unwrap_or("");
    [
        "green", "yellow", "orange", "red", "purple", "blue", "sky", "lime", "pink", "black",
    ]
    .iter()
    .position(|c| *c == base)
    .unwrap_or(usize::MAX)
}

/// Display name for a label value: the label's name, else its capitalized
/// color, else "Unnamed".
fn label_value_name(l: &TrelloLabel) -> String {
    if !l.name.is_empty() {
        return l.name.clone();
    }
    match l.color.as_deref() {
        Some(c) if !c.is_empty() => {
            let mut chars = c.chars();
            match chars.next() {
                Some(f) => f.to_uppercase().collect::<String>() + chars.as_str(),
                None => "Unnamed".to_string(),
            }
        }
        _ => "Unnamed".to_string(),
    }
}

/// "YYYY-MM-DD" from a Trello datetime ("2026-07-20T17:00:00.000Z").
fn date_part(dt: &str) -> String {
    dt.split('T').next().unwrap_or(dt).to_string()
}

/// Guess a MIME type from a filename extension (Linear-converter parity).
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

// =============================================================================
// Entry point
// =============================================================================

/// Convert an assembled Trello board into a [`SpaceExport`] plus warnings and
/// the attachment-URL map.
pub fn trello_to_space_export(src: &TrelloBoardData) -> TrelloConversion {
    let mut warnings: Vec<String> = Vec::new();
    let mut attachments: Vec<ExportAttachment> = Vec::new();
    let mut attachment_urls: HashMap<String, String> = HashMap::new();

    let space_id = det_id("space", &src.board.id);
    let space_name = if src.board.name.is_empty() {
        "Trello board".to_string()
    } else {
        src.board.name.clone()
    };
    let now = chrono::Utc::now().to_rfc3339();

    // ── Users: board members only (emails are never available) ────────────────
    let mut members_sorted = src.members.clone();
    members_sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let users: Vec<ExportUser> = members_sorted
        .iter()
        .map(|m| ExportUser {
            id: det_id("user", &m.id),
            display_name: if !m.full_name.is_empty() {
                m.full_name.clone()
            } else if !m.username.is_empty() {
                m.username.clone()
            } else {
                "Unknown user".to_string()
            },
            email: None,
        })
        .collect();
    let member_ids: HashSet<&str> = src.members.iter().map(|m| m.id.as_str()).collect();
    let member_name_by_id: HashMap<&str, &str> = src
        .members
        .iter()
        .map(|m| {
            (
                m.id.as_str(),
                if m.full_name.is_empty() {
                    m.username.as_str()
                } else {
                    m.full_name.as_str()
                },
            )
        })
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
        short_id_prefix: Some("T".to_string()),
        short_id_visible: true,
        created_at: now.clone(),
    };

    // ── Labels: Status (lists) + "Label" (card labels) + dropdown customs ─────
    let label_build = build_labels(src, &mut warnings);

    // ── Items: cards ordered by (list board-order, card pos) ─────────────────
    let list_rank: HashMap<&str, usize> = label_build
        .ordered_list_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();
    let closed_list_ids: HashSet<&str> = src
        .lists
        .iter()
        .filter(|l| l.closed)
        .map(|l| l.id.as_str())
        .collect();

    let mut cards_sorted: Vec<&TrelloCard> = src.cards.iter().collect();
    cards_sorted.sort_by(|a, b| {
        let ra = list_rank.get(a.id_list.as_str()).unwrap_or(&usize::MAX);
        let rb = list_rank.get(b.id_list.as_str()).unwrap_or(&usize::MAX);
        ra.cmp(rb)
            .then_with(|| {
                a.pos
                    .partial_cmp(&b.pos)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut due_complete_count = 0usize;
    let mut foreign_inline_count = 0usize;
    let mut items: Vec<ExportItem> = Vec::with_capacity(cards_sorted.len());

    for card in &cards_sorted {
        let item_id = det_id("item", &card.id);
        let mut labels: HashMap<String, String> = HashMap::new();

        // Status from the card's list.
        if let Some(value_id) = label_build.status_value_by_list.get(card.id_list.as_str()) {
            labels.insert(label_build.status_label_id.clone(), value_id.clone());
        }

        // Card labels → "Label", first-wins + warning.
        let resolvable: Vec<&String> = card
            .id_labels
            .iter()
            .filter(|id| label_build.label_value_by_label.contains_key(id.as_str()))
            .collect();
        if let Some(first) = resolvable.first() {
            labels.insert(
                label_build.label_label_id.clone(),
                label_build.label_value_by_label[first.as_str()].clone(),
            );
            if resolvable.len() > 1 {
                warnings.push(format!(
                    "card {} had {} labels; Label keeps only the first ({} dropped)",
                    card.id_short,
                    resolvable.len(),
                    resolvable.len() - 1
                ));
            }
        }

        // Dropdown custom-field values.
        for cfi in &card.custom_field_items {
            if let Some(id_value) = cfi.id_value.as_deref().filter(|v| !v.is_empty()) {
                if let Some((label_id, value_by_option)) = label_build
                    .custom_label_by_field
                    .get(cfi.id_custom_field.as_str())
                {
                    if let Some(value_id) = value_by_option.get(id_value) {
                        labels.insert(label_id.clone(), value_id.clone());
                    }
                }
            }
        }

        // ── Description: desc (inline rewrite) + checklists + links ───────────
        let mut sections: Vec<String> = Vec::new();
        let desc =
            rewrite_inline_attachments(&card.desc, card, &space_id, &mut foreign_inline_count);
        if !desc.trim().is_empty() {
            sections.push(desc);
        }
        let mut checklists = card.checklists.clone();
        checklists.sort_by(|a, b| {
            a.pos
                .partial_cmp(&b.pos)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for chk in &checklists {
            sections.push(checklist_markdown(chk, &member_name_by_id));
        }
        let links: Vec<&TrelloAttachment> = card
            .attachments
            .iter()
            .filter(|a| !a.is_upload && !a.url.is_empty())
            .collect();
        if !links.is_empty() {
            let mut s = String::from("**Links**\n");
            for l in &links {
                let name = if l.name.is_empty() || l.name == l.url {
                    l.url.clone()
                } else {
                    l.name.clone()
                };
                s.push_str(&format!("\n- [{}]({})", name, l.url));
            }
            sections.push(s);
        }
        let full_md = sections.join("\n\n");
        let (description_yjs, description_text) = if full_md.trim().is_empty() {
            (None, None)
        } else {
            (markdown_to_content_yjs(&full_md), Some(full_md))
        };

        // ── Uploaded attachments → manifest + URL map ──────────────────────────
        for att in card.attachments.iter().filter(|a| a.is_upload) {
            mint_attachment(att, &member_ids, &provenance_user, &now, &mut attachments);
            if !att.url.is_empty() {
                attachment_urls.insert(det_id("attachment", &att.id), att.url.clone());
            }
        }

        if card.due_complete {
            due_complete_count += 1;
        }

        // Archived: the card itself, or its (archived) list. Only a directly
        // archived card carries a Trello `dateClosed`.
        let in_closed_list = closed_list_ids.contains(card.id_list.as_str());
        let archived = card.closed || in_closed_list;
        let archived_at = if card.closed {
            card.date_closed.clone()
        } else {
            None
        };

        items.push(ExportItem {
            id: item_id,
            short_id: if card.id_short > 0 {
                Some(card.id_short)
            } else {
                None
            },
            title: card.name.clone(),
            description_text,
            description_yjs,
            labels,
            assignee_user_ids: card.id_members.iter().map(|m| det_id("user", m)).collect(),
            assignee_team_ids: Vec::new(),
            due_date: card.due.as_deref().map(date_part),
            start_date: card.start.as_deref().map(date_part),
            milestone_id: None,
            cycle_id: None,
            parent_id: None,
            blocked_by: Vec::new(),
            duplicate_of: None,
            archived,
            deep_archived: false,
            created_at: created_at_from_id(&card.id),
            created_by: None,
            updated_at: card.date_last_activity.clone(),
            archived_at,
            completion_prompt: None,
            completion_note_text: None,
            completion_note_yjs: None,
            comments: Vec::new(),
        });
    }

    // ── Comments: group actions by card, chronological (ids are time-ordered) ─
    let mut item_idx_by_card: HashMap<&str, usize> = HashMap::new();
    for (idx, card) in cards_sorted.iter().enumerate() {
        item_idx_by_card.insert(card.id.as_str(), idx);
    }
    let mut actions_sorted: Vec<&TrelloCommentAction> = src.comment_actions.iter().collect();
    actions_sorted.sort_by(|a, b| a.id.cmp(&b.id));
    let mut orphan_comments = 0usize;
    for action in actions_sorted {
        let Some(card_id) = action.data.card.as_ref().map(|c| c.id.as_str()) else {
            orphan_comments += 1;
            continue;
        };
        let Some(&item_idx) = item_idx_by_card.get(card_id) else {
            orphan_comments += 1;
            continue;
        };
        let author_id = action
            .member_creator
            .as_ref()
            .filter(|m| !m.id.is_empty())
            .map(|m| det_id("user", &m.id))
            .unwrap_or_else(|| Uuid::nil().to_string());
        let author_name = action
            .member_creator
            .as_ref()
            .map(|m| {
                if m.full_name.is_empty() {
                    m.username.clone()
                } else {
                    m.full_name.clone()
                }
            })
            .filter(|n| !n.is_empty());
        let text = action.data.text.clone();
        items[item_idx].comments.push(ExportComment {
            id: det_id("comment", &action.id),
            author_id,
            author_name,
            content_text: if text.trim().is_empty() {
                None
            } else {
                Some(text.clone())
            },
            content_yjs: markdown_to_content_yjs(&text),
            created_at: action
                .date
                .clone()
                .or_else(|| created_at_from_id(&action.id)),
            edited_at: action.data.date_last_edited.clone(),
            deleted: false,
            deleted_at: None,
            parent_id: None, // Trello comments are flat
            reactions: HashMap::new(),
        });
    }
    if orphan_comments > 0 {
        warnings.push(format!(
            "{orphan_comments} comment(s) referenced a card outside the import and were dropped"
        ));
    }
    if due_complete_count > 0 {
        warnings.push(format!(
            "{due_complete_count} card(s) were marked complete; completion in Wodo comes from the Status value"
        ));
    }
    if foreign_inline_count > 0 {
        warnings.push(format!(
            "{foreign_inline_count} inline image(s) referenced an attachment outside the import and were left as-is"
        ));
    }

    // ── Views ──────────────────────────────────────────────────────────────────
    let views = build_views(&label_build.status_label_id);

    // ── Overview: the board description ───────────────────────────────────────
    let (overview_text, overview_yjs) = if src.board.desc.trim().is_empty() {
        (None, None)
    } else {
        (
            Some(src.board.desc.clone()),
            markdown_to_content_yjs(&src.board.desc),
        )
    };

    let export = SpaceExport {
        format: "wodo-space-export-v2".to_string(),
        exported_at: now,
        space,
        labels: label_build.labels,
        milestones: ExportMilestones {
            order: Vec::new(),
            definitions: HashMap::new(),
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

    TrelloConversion {
        export,
        warnings,
        attachment_urls,
    }
}

// =============================================================================
// Description assembly helpers
// =============================================================================

/// Rewrite inline references to this card's own uploaded attachments
/// (`https://trello.com/1/cards/{card}/attachments/{att}/download/…`) to the
/// Wodo attachment route. Inline Trello attachment URLs that do NOT belong to
/// this card are counted (they would 401 after import) and left as-is.
fn rewrite_inline_attachments(
    desc: &str,
    card: &TrelloCard,
    space_id: &str,
    foreign_count: &mut usize,
) -> String {
    if desc.is_empty() {
        return String::new();
    }
    let mut out = desc.to_string();
    for att in card.attachments.iter().filter(|a| a.is_upload) {
        if att.url.is_empty() || !out.contains(att.url.as_str()) {
            continue;
        }
        let att_id = det_id("attachment", &att.id);
        out = out.replace(
            att.url.as_str(),
            &format!("/api/spaces/{space_id}/attachments/{att_id}"),
        );
    }
    // Anything still pointing at a Trello attachment download is foreign.
    *foreign_count += out.matches("https://trello.com/1/cards/").count();
    out
}

/// Render one checklist as a Markdown heading + task list. Advanced-checklist
/// extras (per-item due / member) append as plain text — checklist items are
/// deliberately description content, not Wodo items.
fn checklist_markdown(chk: &TrelloChecklist, member_name_by_id: &HashMap<&str, &str>) -> String {
    let mut s = format!("### {}\n", chk.name);
    let mut items = chk.check_items.clone();
    items.sort_by(|a, b| {
        a.pos
            .partial_cmp(&b.pos)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for it in &items {
        let mark = if it.state == "complete" { "x" } else { " " };
        let mut extras: Vec<String> = Vec::new();
        if let Some(due) = it.due.as_deref().filter(|d| !d.is_empty()) {
            extras.push(format!("due {}", date_part(due)));
        }
        if let Some(member) = it
            .id_member
            .as_deref()
            .and_then(|m| member_name_by_id.get(m))
        {
            extras.push((*member).to_string());
        }
        let suffix = if extras.is_empty() {
            String::new()
        } else {
            format!(" ({})", extras.join(", "))
        };
        s.push_str(&format!("\n- [{}] {}{}", mark, it.name, suffix));
    }
    s
}

/// Mint an `ExportAttachment` for an uploaded Trello attachment. Uploader
/// resolves through the board's members; unknown uploaders fall back to the
/// provenance user.
fn mint_attachment(
    att: &TrelloAttachment,
    member_ids: &HashSet<&str>,
    provenance_user: &str,
    now: &str,
    attachments: &mut Vec<ExportAttachment>,
) {
    let filename = if att.name.is_empty() {
        "attachment".to_string()
    } else {
        att.name.clone()
    };
    let content_type = att
        .mime_type
        .clone()
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| guess_content_type(&filename));
    attachments.push(ExportAttachment {
        id: det_id("attachment", &att.id),
        filename,
        content_type,
        size_bytes: att.bytes.unwrap_or(0),
        uploaded_by: att
            .id_member
            .as_deref()
            .filter(|m| member_ids.contains(m))
            .map(|m| det_id("user", m))
            .unwrap_or_else(|| provenance_user.to_string()),
        uploaded_at: att
            .date
            .clone()
            .or_else(|| created_at_from_id(&att.id))
            .unwrap_or_else(|| now.to_string()),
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
    status_value_by_list: HashMap<String, String>, // list id → value id
    /// Open lists in pos order, then closed lists in pos order — the board
    /// order used both for Status values and item ordering.
    ordered_list_ids: Vec<String>,
    label_label_id: String,
    label_value_by_label: HashMap<String, String>, // trello label id → value id
    /// custom field id → (label id, option id → value id); dropdowns only.
    custom_label_by_field: HashMap<String, (String, HashMap<String, String>)>,
}

fn build_labels(src: &TrelloBoardData, warnings: &mut Vec<String>) -> LabelBuild {
    let mut order: Vec<String> = Vec::new();
    let mut definitions: HashMap<String, TemplateLabelDef> = HashMap::new();

    // ── Status: open lists by pos, then archived lists by pos (deprecated) ────
    let status_label_id = det_id("label", "status");
    let mut status_value_by_list: HashMap<String, String> = HashMap::new();
    let mut ordered_lists: Vec<&TrelloList> = src.lists.iter().collect();
    ordered_lists.sort_by(|a, b| {
        a.closed
            .cmp(&b.closed)
            .then_with(|| {
                a.pos
                    .partial_cmp(&b.pos)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.id.cmp(&b.id))
    });
    let ordered_list_ids: Vec<String> = ordered_lists.iter().map(|l| l.id.clone()).collect();
    {
        let mut values_order = Vec::new();
        let mut values = HashMap::new();
        let mut any_completion = false;
        for list in &ordered_lists {
            let value_id = det_id("status_value", &list.id);
            let completion = !list.closed && is_completion_name(&list.name);
            any_completion |= completion;
            values_order.push(value_id.clone());
            values.insert(
                value_id.clone(),
                TemplateLabelValue {
                    id: value_id.clone(),
                    name: list.name.clone(),
                    color: if completion {
                        "#22C55E".to_string()
                    } else {
                        "#6B7280".to_string()
                    },
                    is_completion_state: completion,
                    deprecated: list.closed,
                    ..Default::default()
                },
            );
            status_value_by_list.insert(list.id.clone(), value_id);
        }
        if !values_order.is_empty() {
            if !any_completion {
                warnings.push(
                    "no list name looked like a completion state; edit the Status label after import to mark one"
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

    // ── "Label": board labels in palette order, then by name ──────────────────
    let label_label_id = det_id("label", "label");
    let mut label_value_by_label: HashMap<String, String> = HashMap::new();
    {
        let mut board_labels: Vec<&TrelloLabel> = src.labels.iter().collect();
        board_labels.sort_by(|a, b| {
            trello_color_rank(a.color.as_deref())
                .cmp(&trello_color_rank(b.color.as_deref()))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        });
        // Skip the default unnamed labels Trello pre-creates on every board
        // UNLESS a card actually uses them — otherwise every import grows an
        // "Unnamed" rainbow.
        let used: HashSet<&str> = src
            .cards
            .iter()
            .flat_map(|c| c.id_labels.iter().map(String::as_str))
            .collect();
        let mut values_order = Vec::new();
        let mut values = HashMap::new();
        for l in &board_labels {
            if l.name.is_empty() && !used.contains(l.id.as_str()) {
                continue;
            }
            let value_id = det_id("label_value", &l.id);
            values_order.push(value_id.clone());
            values.insert(
                value_id.clone(),
                TemplateLabelValue {
                    id: value_id.clone(),
                    name: label_value_name(l),
                    color: trello_color_hex(l.color.as_deref()),
                    ..Default::default()
                },
            );
            label_value_by_label.insert(l.id.clone(), value_id);
        }
        if !values_order.is_empty() {
            order.push(label_label_id.clone());
            definitions.insert(
                label_label_id.clone(),
                TemplateLabelDef {
                    id: label_label_id.clone(),
                    name: "Label".to_string(),
                    icon: "tag".to_string(),
                    values_order,
                    values,
                    ..Default::default()
                },
            );
        }
    }

    // ── Dropdown custom fields → one label each; others dropped + warned ──────
    let mut custom_label_by_field: HashMap<String, (String, HashMap<String, String>)> =
        HashMap::new();
    for field in &src.custom_fields {
        if field.field_type == "list" {
            let label_id = det_id("label", &format!("customfield:{}", field.id));
            let mut options: Vec<&TrelloCustomFieldOption> = field.options.iter().collect();
            options.sort_by(|a, b| {
                a.pos
                    .partial_cmp(&b.pos)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.id.cmp(&b.id))
            });
            let mut values_order = Vec::new();
            let mut values = HashMap::new();
            let mut value_by_option: HashMap<String, String> = HashMap::new();
            for opt in &options {
                let value_id = det_id("cf_value", &opt.id);
                values_order.push(value_id.clone());
                values.insert(
                    value_id.clone(),
                    TemplateLabelValue {
                        id: value_id.clone(),
                        name: opt.value.text.clone(),
                        color: trello_color_hex(opt.color.as_deref()),
                        ..Default::default()
                    },
                );
                value_by_option.insert(opt.id.clone(), value_id);
            }
            if values_order.is_empty() {
                continue;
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
            custom_label_by_field.insert(field.id.clone(), (label_id, value_by_option));
        } else {
            // Count card values actually lost for this field.
            let n = src
                .cards
                .iter()
                .flat_map(|c| c.custom_field_items.iter())
                .filter(|cfi| {
                    cfi.id_custom_field == field.id
                        && (cfi.value.is_some() || cfi.id_value.is_some())
                })
                .count();
            if n > 0 {
                warnings.push(format!(
                    "{n} card value(s) of custom field '{}' ({}) were dropped (no Wodo analog)",
                    field.name, field.field_type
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
        status_value_by_list,
        ordered_list_ids,
        label_label_id,
        label_value_by_label,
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

    fn list(id: &str, name: &str, pos: f64, closed: bool) -> TrelloList {
        TrelloList {
            id: id.to_string(),
            name: name.to_string(),
            pos,
            closed,
        }
    }

    fn label(id: &str, name: &str, color: Option<&str>) -> TrelloLabel {
        TrelloLabel {
            id: id.to_string(),
            name: name.to_string(),
            color: color.map(String::from),
        }
    }

    fn member(id: &str, username: &str, full_name: &str) -> TrelloMember {
        TrelloMember {
            id: id.to_string(),
            username: username.to_string(),
            full_name: full_name.to_string(),
        }
    }

    fn card(id: &str, id_short: i64, name: &str, id_list: &str, pos: f64) -> TrelloCard {
        TrelloCard {
            id: id.to_string(),
            id_short,
            name: name.to_string(),
            id_list: id_list.to_string(),
            pos,
            ..Default::default()
        }
    }

    /// A board exercising every mapping branch (mirrors the live test board
    /// `trello.com/b/T5ecY1Qo`).
    fn full_board() -> TrelloBoardData {
        // Card ids: first 8 hex chars are Unix seconds (0x6a4c2cab ≈ 2026-07-06).
        let mut multi_label = card(
            "6a4c2cb0000000000000c001",
            1,
            "Fix login crash",
            "l_todo",
            1.0,
        );
        multi_label.id_labels = vec!["lb_bug".into(), "lb_urg".into(), "lb_anon".into()];
        multi_label.id_members = vec!["m_alice".into(), "m_bob".into()];
        multi_label.due = Some("2026-07-20T17:00:00.000Z".into());
        multi_label.start = Some("2026-07-10T09:00:00.000Z".into());
        multi_label.desc = "## Repro\n\nTap **Login**".into();
        multi_label.custom_field_items = vec![
            TrelloCustomFieldItem {
                id_custom_field: "cf_prio".into(),
                id_value: Some("opt_high".into()),
                value: None,
            },
            TrelloCustomFieldItem {
                id_custom_field: "cf_customer".into(),
                id_value: None,
                value: Some(serde_json::json!({"text": "ACME Corp"})),
            },
        ];

        let mut with_checklist = card("6a4c2cb1000000000000c002", 2, "Payment flow", "l_prog", 1.0);
        with_checklist.checklists = vec![TrelloChecklist {
            id: "chk1".into(),
            name: "QA steps".into(),
            pos: 1.0,
            check_items: vec![
                TrelloCheckItem {
                    id: "ci2".into(),
                    name: "Test 3-D Secure".into(),
                    state: "incomplete".into(),
                    pos: 2.0,
                    due: Some("2026-07-25T12:00:00.000Z".into()),
                    id_member: Some("m_alice".into()),
                },
                TrelloCheckItem {
                    id: "ci1".into(),
                    name: "Test expired card".into(),
                    state: "complete".into(),
                    pos: 1.0,
                    due: None,
                    id_member: None,
                },
            ],
        }];

        let mut with_attachments =
            card("6a4c2cb2000000000000c003", 3, "Logo refresh", "l_todo", 2.0);
        with_attachments.attachments = vec![
            TrelloAttachment {
                id: "att_up".into(),
                name: "tiny.png".into(),
                url: "https://trello.com/1/cards/6a4c2cb2000000000000c003/attachments/att_up/download/tiny.png".into(),
                bytes: None, // Trello can omit sizes — fetcher backfills
                is_upload: true,
                mime_type: Some("image/png".into()),
                date: Some("2026-07-06T22:31:00.000Z".into()),
                id_member: Some("m_alice".into()),
            },
            TrelloAttachment {
                id: "att_link".into(),
                name: "Wodo homepage".into(),
                url: "https://www.wodo.io".into(),
                bytes: None,
                is_upload: false,
                mime_type: None,
                date: None,
                id_member: None,
            },
        ];
        with_attachments.desc =
            "Draft:\n\n![tiny](https://trello.com/1/cards/6a4c2cb2000000000000c003/attachments/att_up/download/tiny.png)".into();

        let mut archived_card = card("6a4c2cb3000000000000c004", 4, "Old notes", "l_done", 1.0);
        archived_card.closed = true;
        archived_card.date_closed = Some("2026-07-06T22:31:21.257Z".into());

        // Sits in the archived list — not closed itself, but must import archived.
        let in_archived_list = card("6a4c2cb4000000000000c005", 5, "Legacy", "l_old", 1.0);

        let mut due_complete = card("6a4c2cb5000000000000c006", 6, "Update deps", "l_prog", 2.0);
        due_complete.due = Some("2026-07-01T12:00:00.000Z".into());
        due_complete.due_complete = true;

        TrelloBoardData {
            board: TrelloBoard {
                id: "6a4c2cab27dd01646e145fa1".into(),
                name: "Wodo Import Test Board".into(),
                desc: "# Team Handbook\n\nTracks the **mobile app** work.".into(),
            },
            lists: vec![
                // Deliberately out of order: pos decides, then closed lists last.
                list("l_done", "Done", 4.0, false),
                list("l_ideas", "Ideas", 1.0, false),
                list("l_todo", "To Do", 2.0, false),
                list("l_prog", "In Progress", 3.0, false),
                list("l_old", "Old Stuff", 5.0, true),
            ],
            labels: vec![
                label("lb_bug", "Bug", Some("red")),
                label("lb_fea", "Feature", Some("green")),
                label("lb_urg", "Urgent", Some("orange")),
                label("lb_anon", "", Some("purple")), // unnamed, used by a card
                label("lb_default", "", Some("yellow")), // unnamed default, unused → skipped
            ],
            members: vec![
                member("m_alice", "alice", "Alice Admin"),
                member("m_bob", "bob", "Bob Builder"),
            ],
            custom_fields: vec![
                TrelloCustomField {
                    id: "cf_prio".into(),
                    name: "Priority".into(),
                    field_type: "list".into(),
                    options: vec![
                        TrelloCustomFieldOption {
                            id: "opt_high".into(),
                            value: TrelloCustomFieldOptionValue {
                                text: "High".into(),
                            },
                            color: Some("red".into()),
                            pos: 1.0,
                        },
                        TrelloCustomFieldOption {
                            id: "opt_low".into(),
                            value: TrelloCustomFieldOptionValue { text: "Low".into() },
                            color: Some("green".into()),
                            pos: 2.0,
                        },
                    ],
                },
                TrelloCustomField {
                    id: "cf_customer".into(),
                    name: "Customer".into(),
                    field_type: "text".into(),
                    options: vec![],
                },
            ],
            cards: vec![
                multi_label,
                with_checklist,
                with_attachments,
                archived_card,
                in_archived_list,
                due_complete,
            ],
            comment_actions: vec![
                // Newest-first, as the API returns them; converter re-sorts.
                TrelloCommentAction {
                    id: "6a4c2cc2000000000000a002".into(),
                    date: Some("2026-07-06T22:31:20.258Z".into()),
                    member_creator: Some(TrelloActionMember {
                        id: "m_bob".into(),
                        username: "bob".into(),
                        full_name: "Bob Builder".into(),
                    }),
                    data: TrelloCommentData {
                        text: "Second: with **bold**".into(),
                        card: Some(TrelloCardRef {
                            id: "6a4c2cb1000000000000c002".into(),
                        }),
                        date_last_edited: None,
                    },
                },
                TrelloCommentAction {
                    id: "6a4c2cc1000000000000a001".into(),
                    date: Some("2026-07-06T22:31:10.000Z".into()),
                    member_creator: Some(TrelloActionMember {
                        id: "m_alice".into(),
                        username: "alice".into(),
                        full_name: "Alice Admin".into(),
                    }),
                    data: TrelloCommentData {
                        text: "First comment".into(),
                        card: Some(TrelloCardRef {
                            id: "6a4c2cb1000000000000c002".into(),
                        }),
                        date_last_edited: Some("2026-07-06T23:00:00.000Z".into()),
                    },
                },
            ],
        }
    }

    #[test]
    fn created_at_decodes_id_timestamp() {
        // 0x6a4c2cab = 1783442603 → 2026-07-06T22:03:23Z-ish; assert the year.
        let ts = created_at_from_id("6a4c2cab27dd01646e145fa1").expect("valid id");
        assert!(ts.starts_with("2026-07-06"), "got {ts}");
        assert_eq!(created_at_from_id("zzz"), None);
    }

    #[test]
    fn completion_heuristic() {
        for name in ["Done", "done", "COMPLETED", "Shipped", "Klaar", "Done ✓"] {
            assert!(is_completion_name(name), "{name} should complete");
        }
        for name in ["Ideas", "To Do", "Donezo", "In Progress", "Backlog"] {
            assert!(!is_completion_name(name), "{name} should NOT complete");
        }
    }

    #[test]
    fn color_table_and_rank() {
        assert_eq!(trello_color_hex(Some("green")), "#22C55E");
        assert_eq!(trello_color_hex(Some("green_dark")), "#22C55E"); // variant → base
        assert_eq!(trello_color_hex(Some("sky_light")), "#0EA5E9");
        assert_eq!(trello_color_hex(None), "#6B7280");
        assert!(trello_color_rank(Some("green")) < trello_color_rank(Some("black")));
        assert_eq!(trello_color_rank(Some("nope")), usize::MAX);
    }

    #[test]
    fn status_label_orders_lists_and_deprecates_archived() {
        let conv = trello_to_space_export(&full_board());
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
            vec!["Ideas", "To Do", "In Progress", "Done", "Old Stuff"],
            "open lists by pos, archived last"
        );
        let done = status.values.values().find(|v| v.name == "Done").unwrap();
        assert!(done.is_completion_state, "Done matches the heuristic");
        assert!(!done.deprecated);
        let old = status
            .values
            .values()
            .find(|v| v.name == "Old Stuff")
            .unwrap();
        assert!(old.deprecated, "archived list → deprecated value");
        assert!(!old.is_completion_state);
        // Status is primary.
        assert_eq!(
            conv.export.labels.primary_label_id.as_deref(),
            Some(det_id("label", "status").as_str())
        );
    }

    #[test]
    fn card_labels_first_wins_with_warning_and_unused_unnamed_skipped() {
        let conv = trello_to_space_export(&full_board());
        let label_def = conv
            .export
            .labels
            .definitions
            .get(&det_id("label", "label"))
            .expect("Label label");
        assert_eq!(label_def.name, "Label");
        let names: Vec<&str> = label_def
            .values_order
            .iter()
            .map(|v| label_def.values[v].name.as_str())
            .collect();
        // Palette order: green, orange, purple come before red? No: green(0) < orange(2) < red(3)?
        // Rank: green=0, yellow=1, orange=2, red=3, purple=4 → Feature, Urgent, Bug, Purple.
        assert_eq!(names, vec!["Feature", "Urgent", "Bug", "Purple"]);
        // The unused unnamed default label was skipped entirely.
        assert!(!label_def.values.values().any(|v| v.name == "Yellow"));
        // Multi-label card keeps its FIRST label (Bug) and warns.
        let item = conv
            .export
            .items
            .iter()
            .find(|i| i.short_id == Some(1))
            .unwrap();
        assert_eq!(
            item.labels.get(&det_id("label", "label")),
            Some(&det_id("label_value", "lb_bug"))
        );
        assert!(
            conv.warnings
                .iter()
                .any(|w| w.contains("card 1 had 3 labels; Label keeps only the first (2 dropped)")),
            "warnings: {:?}",
            conv.warnings
        );
    }

    #[test]
    fn item_fields_dates_assignees_and_ordering() {
        let conv = trello_to_space_export(&full_board());
        let items = &conv.export.items;
        // Global order: (list board-order, card pos).
        let titles: Vec<&str> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Fix login crash", // To Do pos 1
                "Logo refresh",    // To Do pos 2
                "Payment flow",    // In Progress pos 1
                "Update deps",     // In Progress pos 2
                "Old notes",       // Done
                "Legacy",          // Old Stuff (archived list)
            ]
        );
        let item = &items[0];
        assert_eq!(item.short_id, Some(1));
        assert_eq!(
            item.due_date.as_deref(),
            Some("2026-07-20"),
            "date truncated"
        );
        assert_eq!(item.start_date.as_deref(), Some("2026-07-10"));
        assert_eq!(item.assignee_user_ids.len(), 2);
        assert!(item.assignee_user_ids.contains(&det_id("user", "m_alice")));
        assert!(item
            .created_at
            .as_deref()
            .unwrap()
            .starts_with("2026-07-06"));
        // Dropdown custom field mapped.
        let (prio_label, _) = ("cf_prio", ());
        assert_eq!(
            item.labels
                .get(&det_id("label", &format!("customfield:{prio_label}"))),
            Some(&det_id("cf_value", "opt_high"))
        );
        // Text custom field dropped + warned.
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("custom field 'Customer' (text)")));
        // dueComplete counted.
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("1 card(s) were marked complete")));
    }

    #[test]
    fn archival_direct_and_via_archived_list() {
        let conv = trello_to_space_export(&full_board());
        let old_notes = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Old notes")
            .unwrap();
        assert!(old_notes.archived);
        assert_eq!(
            old_notes.archived_at.as_deref(),
            Some("2026-07-06T22:31:21.257Z"),
            "dateClosed carried"
        );
        let legacy = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Legacy")
            .unwrap();
        assert!(legacy.archived, "card in archived list imports archived");
        assert_eq!(legacy.archived_at, None);
        assert!(!legacy.deep_archived);
    }

    #[test]
    fn checklist_renders_as_task_list_with_advanced_extras() {
        let conv = trello_to_space_export(&full_board());
        let item = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Payment flow")
            .unwrap();
        let desc = item.description_text.as_deref().unwrap();
        assert!(desc.contains("### QA steps"), "{desc}");
        // Items in pos order; complete → checked; advanced extras appended.
        let ci1 = desc.find("- [x] Test expired card").expect("checked item");
        let ci2 = desc
            .find("- [ ] Test 3-D Secure (due 2026-07-25, Alice Admin)")
            .expect("unchecked with extras");
        assert!(ci1 < ci2, "pos order preserved");
        assert!(item.description_yjs.is_some(), "yjs blob emitted");
    }

    #[test]
    fn attachments_upload_vs_link_and_inline_rewrite() {
        let conv = trello_to_space_export(&full_board());
        // Uploaded attachment minted with URL for the fetcher.
        let att_id = det_id("attachment", "att_up");
        let att = conv
            .export
            .attachments
            .iter()
            .find(|a| a.id == att_id)
            .expect("uploaded attachment minted");
        assert_eq!(att.filename, "tiny.png");
        assert_eq!(att.content_type, "image/png");
        assert_eq!(att.uploaded_by, det_id("user", "m_alice"));
        assert!(conv.attachment_urls.contains_key(&att_id));
        // Link attachment NOT minted; appended as a Links section instead.
        assert!(!conv
            .export
            .attachments
            .iter()
            .any(|a| a.id == det_id("attachment", "att_link")));
        let item = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Logo refresh")
            .unwrap();
        let desc = item.description_text.as_deref().unwrap();
        assert!(desc.contains("**Links**"), "{desc}");
        assert!(desc.contains("- [Wodo homepage](https://www.wodo.io)"));
        // Inline image rewritten to the Wodo attachment route.
        let space_id = &conv.export.space.id;
        assert!(
            desc.contains(&format!(
                "![tiny](/api/spaces/{space_id}/attachments/{att_id})"
            )),
            "{desc}"
        );
        assert!(
            !desc.contains("https://trello.com/1/cards/"),
            "no Trello URL left"
        );
    }

    #[test]
    fn comments_sorted_chronologically_with_authors() {
        let conv = trello_to_space_export(&full_board());
        let item = conv
            .export
            .items
            .iter()
            .find(|i| i.title == "Payment flow")
            .unwrap();
        assert_eq!(item.comments.len(), 2);
        assert_eq!(
            item.comments[0].content_text.as_deref(),
            Some("First comment"),
            "action id order == chronological"
        );
        assert_eq!(item.comments[0].author_id, det_id("user", "m_alice"));
        assert_eq!(item.comments[0].author_name.as_deref(), Some("Alice Admin"));
        assert_eq!(
            item.comments[0].edited_at.as_deref(),
            Some("2026-07-06T23:00:00.000Z")
        );
        assert!(item.comments[1].content_yjs.is_some());
        assert!(item.comments.iter().all(|c| c.parent_id.is_none()));
    }

    #[test]
    fn space_metadata_users_and_overview() {
        let conv = trello_to_space_export(&full_board());
        let export = &conv.export;
        assert_eq!(export.space.name, "Wodo Import Test Board");
        assert_eq!(export.space.slug, "wodo-import-test-board");
        assert_eq!(export.space.short_id_prefix.as_deref(), Some("T"));
        assert_eq!(export.users.len(), 2);
        assert!(
            export.users.iter().all(|u| u.email.is_none()),
            "no emails, ever"
        );
        assert!(export.overview_yjs.is_some(), "board desc → overview");
        assert!(export.cycles.is_empty());
        assert!(export.milestones.order.is_empty());
        assert_eq!(export.views.order.len(), 1);
    }

    #[test]
    fn no_completion_list_warns() {
        let mut data = full_board();
        for l in &mut data.lists {
            if l.name == "Done" {
                l.name = "Column D".into();
            }
        }
        let conv = trello_to_space_export(&data);
        assert!(conv
            .warnings
            .iter()
            .any(|w| w.contains("no list name looked like a completion state")));
    }

    /// The produced export must import cleanly (the round-trip oracle).
    #[test]
    fn export_builds_space_without_warnings_about_structure() {
        let conv = trello_to_space_export(&full_board());
        // Map both users so assignments survive.
        let mut user_map = HashMap::new();
        user_map.insert(det_id("user", "m_alice"), IMPORTER.to_string());
        user_map.insert(
            det_id("user", "m_bob"),
            "dddddddd-0000-0000-0000-000000000004".to_string(),
        );
        let maps = ImportMaps {
            user_map,
            team_map: HashMap::new(),
        };
        let result = build_space_from_export(&conv.export, NEW_SPACE, IMPORTER, &maps);
        assert_eq!(
            result.max_short_id, 6,
            "short id counter seeds past the highest card number"
        );
        assert!(
            result.warnings.is_empty(),
            "clean import: {:?}",
            result.warnings
        );
    }
}
