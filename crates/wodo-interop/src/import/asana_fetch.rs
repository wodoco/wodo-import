//! Fetch an Asana project over REST and produce an import-wizard ZIP.
//!
//! Sibling of [`crate::import::jira_fetch`] / [`crate::import::trello_fetch`].
//! Phases: project + sections +
//! custom-field settings, an offset-paged task stream (resume key `"tasks"`),
//! a per-task DFS over subtasks (so display order survives), per-task stories
//! and attachments, a user sweep for names + emails, then attachment
//! downloads. The pure converter ([`crate::import::convert::asana`]) does all
//! the mapping.
//!
//! Auth: a Personal Access Token as `Authorization: Bearer {pat}` on every
//! API call. Attachment `download_url`s are short-lived presigned S3 URLs
//! (~2 minutes) that reject extra auth — so each download is two hops:
//! re-GET the attachment record (Bearer) for a fresh URL, then GET the blob
//! with NO auth header.
//!
//! Rate limits: 150 req/min (free) / 1,500 req/min (paid); a 429 carries
//! `Retry-After` in seconds → a bounded Jira-style retry loop, no proactive
//! header math and no complexity auto-tune.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::fetch::{read_attachment, read_text, FetchBudget};
use super::truncate;
use crate::export::package::SpaceExportZip;
use crate::import::convert::asana::{
    self, AsanaAttachment, AsanaProject, AsanaProjectData, AsanaStory, AsanaTask, AsanaUser,
};

/// Asana's fixed API host. Overridden only by the in-server mock in tests.
pub const DEFAULT_BASE_URL: &str = "https://app.asana.com/api/1.0";

/// Items fetched per page (the API maximum).
pub const DEFAULT_PAGE_SIZE: usize = 100;

/// Subtask recursion cap: Asana nests deeply in theory; past this we keep the
/// tasks already fetched and warn rather than loop forever.
const MAX_SUBTASK_DEPTH: usize = 10;

/// Every task field the converter consumes — Asana returns compact records
/// unless each field is opted into explicitly.
const TASK_OPT_FIELDS: &str = "name,resource_subtype,notes,html_notes,completed,completed_at,\
                               created_at,created_by.gid,modified_at,due_on,due_at,start_on,start_at,\
                               assignee.gid,assignee.name,parent.gid,\
                               memberships.project.gid,memberships.section.gid,\
                               tags.gid,tags.name,tags.color,\
                               custom_fields.gid,custom_fields.name,custom_fields.resource_subtype,\
                               custom_fields.enum_value.gid,custom_fields.multi_enum_values.gid,\
                               custom_fields.number_value,custom_fields.text_value,\
                               custom_fields.date_value,custom_fields.display_value,\
                               dependencies.gid,num_subtasks";

const STORY_OPT_FIELDS: &str =
    "resource_subtype,created_at,created_by.gid,created_by.name,text,html_text";

const ATTACHMENT_OPT_FIELDS: &str = "name,host,size,download_url,permanent_url,view_url,created_at";

const SETTING_OPT_FIELDS: &str = "custom_field.gid,custom_field.name,\
                                  custom_field.resource_subtype,custom_field.enum_options.gid,\
                                  custom_field.enum_options.name,custom_field.enum_options.color,\
                                  custom_field.enum_options.enabled";

/// Tuning knobs for an Asana import run.
pub struct AsanaImportOptions {
    /// Project URL (`https://app.asana.com/0/{gid}/…` or the newer
    /// `…/project/{gid}/…` form) or a bare numeric gid.
    pub project: String,
    /// API base URL (fixed host in production; the mock in tests).
    pub base_url: String,
    /// Records fetched per page (1–100).
    pub page_size: usize,
}

/// Result of a successful import run (archive already streamed to the sink).
pub struct AsanaImportOutput {
    pub bytes_written: u64,
    pub warnings: Vec<String>,
    pub summary: String,
}

// =============================================================================
// Pure helpers (unit-tested below)
// =============================================================================

/// Extract the project gid from user input: a bare numeric gid, the classic
/// `app.asana.com/0/{gid}/…` URL, or the newer `…/project/{gid}/…` URL.
/// Returns `""` when nothing recognizable is found.
pub fn project_gid_from_input(input: &str) -> String {
    let s = input.trim().trim_matches('/');
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        return s.to_string();
    }
    // Newer URL shape: …/project/{gid}[/…]
    if let Some(pos) = s.find("/project/") {
        let rest = &s[pos + "/project/".len()..];
        let gid: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !gid.is_empty() {
            return gid;
        }
    }
    // Classic URL shape: asana.com/0/{gid}[/{task}…] — the first numeric
    // segment after the domain is the project.
    if let Some(pos) = s.find("asana.com/") {
        let rest = &s[pos + "asana.com/".len()..];
        for seg in rest.split(['/', '?', '#']) {
            // Skip the layout-version prefix ("0"/"1") and non-numeric parts.
            if seg.len() > 1 && seg.chars().all(|c| c.is_ascii_digit()) {
                return seg.to_string();
            }
        }
    }
    String::new()
}

/// Seconds to sleep after a 429, from the `Retry-After` header (Asana sends
/// seconds); defaults to 10 when absent/unparseable.
pub fn retry_after_secs(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(10)
}

/// Asana's response envelope for collections.
#[derive(Debug, Deserialize)]
struct Page<T> {
    #[serde(default = "Vec::new")]
    data: Vec<T>,
    #[serde(default)]
    next_page: Option<NextPage>,
}

#[derive(Debug, Deserialize)]
struct NextPage {
    #[serde(default)]
    offset: Option<String>,
}

/// Asana's response envelope for single objects.
#[derive(Debug, Deserialize)]
struct Single<T> {
    data: T,
}

// =============================================================================
// HTTP plumbing
// =============================================================================

/// GET a JSON payload with the Bearer header, honoring 429 + `Retry-After`
/// (bounded retries).
async fn get_json(client: &reqwest::Client, url: &str, pat: &str) -> Result<String, String> {
    for attempt in 0..6u32 {
        let resp = client
            .get(url)
            .bearer_auth(pat)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;

        let status = resp.status();
        if status.as_u16() == 429 {
            let wait = retry_after_secs(
                resp.headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok()),
            );
            tracing::warn!("Asana 429 (attempt {attempt}); sleeping {wait}s");
            tokio::time::sleep(Duration::from_secs(wait)).await;
            continue;
        }

        let text = read_text(resp).await?;
        if !status.is_success() {
            return Err(format!(
                "HTTP {}: {}",
                status.as_u16(),
                truncate(&text, 500)
            ));
        }
        return Ok(text);
    }
    Err("too many 429 retries".to_string())
}

/// GET one object (`{ "data": {…} }`).
async fn get_single<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    pat: &str,
) -> Result<T, String> {
    let text = get_json(client, url, pat).await?;
    let single: Single<T> = serde_json::from_str(&text).map_err(|e| format!("decode: {e}"))?;
    Ok(single.data)
}

/// GET all pages of a collection, following `next_page.offset`. `base_url`
/// already carries its query string; `limit`/`offset` are appended. `resume`
/// seeds the first offset; `checkpoint(stream, offset)` fires per page.
#[allow(clippy::too_many_arguments)]
async fn get_all_pages<T: DeserializeOwned + Serialize>(
    client: &reqwest::Client,
    base_url: &str,
    pat: &str,
    page_size: usize,
    stream: &str,
    resume: &HashMap<String, String>,
    checkpoint: &mut impl FnMut(&str, &str),
    budget: &mut FetchBudget,
) -> Result<Vec<T>, String> {
    let mut out: Vec<T> = Vec::new();
    let mut offset: Option<String> = resume.get(stream).cloned().filter(|c| !c.is_empty());
    loop {
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let mut url = format!("{base_url}{sep}limit={page_size}");
        if let Some(o) = &offset {
            url.push_str(&format!("&offset={o}"));
        }
        let text = get_json(client, &url, pat)
            .await
            .map_err(|e| format!("[{stream}] {e}"))?;
        let page: Page<T> =
            serde_json::from_str(&text).map_err(|e| format!("[{stream}] decode: {e}"))?;
        budget
            .keep(&page.data)
            .map_err(|e| format!("[{stream}] {e}"))?;
        out.extend(page.data);
        offset = page
            .next_page
            .and_then(|n| n.offset)
            .filter(|o| !o.is_empty());
        match &offset {
            Some(o) => checkpoint(stream, o),
            None => break,
        }
    }
    Ok(out)
}

/// Download an attachment's bytes. Two hops: re-GET the attachment record for
/// a fresh presigned `download_url` (Bearer), then GET the blob with **no**
/// auth header — presigned S3 URLs reject extra credentials.
async fn download_attachment(
    client: &reqwest::Client,
    base: &str,
    pat: &str,
    attachment_gid: &str,
) -> Result<Vec<u8>, String> {
    let record_url = format!("{base}/attachments/{attachment_gid}?opt_fields=download_url,name");
    let record: AsanaAttachment = get_single(client, &record_url, pat).await?;
    let url = record
        .download_url
        .filter(|u| !u.is_empty())
        .ok_or_else(|| "no download_url (externally hosted?)".to_string())?;

    let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    read_attachment(resp).await
}

// =============================================================================
// Orchestration
// =============================================================================

/// Fetch an Asana project and build an import-wizard ZIP.
///
/// `pat` is the Personal Access Token. `resume` may carry the task stream's
/// offset under `"tasks"` (offset tokens expire, so resume is best-effort —
/// a stale token restarts from the beginning); `checkpoint(stream, offset)`
/// fires after every task page. The server passes an empty map + a no-op.
pub async fn run_asana_import<W: tokio::io::AsyncWrite + Unpin + Send>(
    client: &reqwest::Client,
    sink: W,
    pat: &str,
    opts: &AsanaImportOptions,
    resume: &HashMap<String, String>,
    mut checkpoint: impl FnMut(&str, &str),
) -> Result<AsanaImportOutput, String> {
    let base = opts.base_url.trim_end_matches('/');
    let project_gid = project_gid_from_input(&opts.project);
    if project_gid.is_empty() {
        return Err("project must be an Asana project URL or numeric gid".to_string());
    }
    let page_size = opts.page_size.clamp(1, 100);
    let mut warnings: Vec<String> = Vec::new();

    let mut budget = FetchBudget::default();

    // ── Project + sections + custom-field settings ────────────────────────────
    let project: AsanaProject = get_single(
        client,
        &format!(
            "{base}/projects/{project_gid}?opt_fields=name,notes,html_notes,created_at,members.gid,members.name"
        ),
        pat,
    )
    .await
    .map_err(|e| format!("[project] {e}"))?;
    budget
        .keep(&project)
        .map_err(|e| format!("[project] {e}"))?;

    let sections = get_all_pages(
        client,
        &format!("{base}/projects/{project_gid}/sections?opt_fields=name"),
        pat,
        page_size,
        "sections",
        &HashMap::new(),
        &mut |_, _| {},
        &mut budget,
    )
    .await?;

    let custom_field_settings = get_all_pages(
        client,
        &format!(
            "{base}/projects/{project_gid}/custom_field_settings?opt_fields={SETTING_OPT_FIELDS}"
        ),
        pat,
        page_size,
        "custom_field_settings",
        &HashMap::new(),
        &mut |_, _| {},
        &mut budget,
    )
    .await?;

    // ── Tasks: the project stream (resumable), then a subtask DFS ─────────────
    let top_level: Vec<AsanaTask> = get_all_pages(
        client,
        &format!("{base}/tasks?project={project_gid}&opt_fields={TASK_OPT_FIELDS}"),
        pat,
        page_size,
        "tasks",
        resume,
        &mut checkpoint,
        &mut budget,
    )
    .await?;

    // DFS so each task's subtasks land directly after it (display order).
    let mut tasks: Vec<AsanaTask> = Vec::with_capacity(top_level.len());
    let mut stack: Vec<(AsanaTask, usize)> = top_level.into_iter().rev().map(|t| (t, 0)).collect();
    let mut depth_capped = 0usize;
    while let Some((task, depth)) = stack.pop() {
        let gid = task.gid.clone();
        let has_subtasks = task.num_subtasks > 0;
        tasks.push(task);
        if !has_subtasks {
            continue;
        }
        if depth >= MAX_SUBTASK_DEPTH {
            depth_capped += 1;
            continue;
        }
        let subtasks: Vec<AsanaTask> = get_all_pages(
            client,
            &format!("{base}/tasks/{gid}/subtasks?opt_fields={TASK_OPT_FIELDS}"),
            pat,
            page_size,
            "subtasks",
            &HashMap::new(),
            &mut |_, _| {},
            &mut budget,
        )
        .await?;
        for sub in subtasks.into_iter().rev() {
            stack.push((sub, depth + 1));
        }
    }
    if depth_capped > 0 {
        warnings.push(format!(
            "{depth_capped} task(s) had subtasks nested deeper than {MAX_SUBTASK_DEPTH} levels; those were not fetched"
        ));
    }

    // ── Stories + attachments, per task ────────────────────────────────────────
    let mut stories_by_task: HashMap<String, Vec<AsanaStory>> = HashMap::new();
    let mut attachments_by_task: HashMap<String, Vec<AsanaAttachment>> = HashMap::new();
    for gid in tasks.iter().map(|t| t.gid.clone()).collect::<Vec<_>>() {
        let stories: Vec<AsanaStory> = get_all_pages(
            client,
            &format!("{base}/tasks/{gid}/stories?opt_fields={STORY_OPT_FIELDS}"),
            pat,
            page_size,
            "stories",
            &HashMap::new(),
            &mut |_, _| {},
            &mut budget,
        )
        .await?;
        if !stories.is_empty() {
            stories_by_task.insert(gid.clone(), stories);
        }
        let atts: Vec<AsanaAttachment> = get_all_pages(
            client,
            &format!("{base}/attachments?parent={gid}&opt_fields={ATTACHMENT_OPT_FIELDS}"),
            pat,
            page_size,
            "attachments",
            &HashMap::new(),
            &mut |_, _| {},
            &mut budget,
        )
        .await?;
        if !atts.is_empty() {
            attachments_by_task.insert(gid, atts);
        }
    }

    // ── Users: everyone referenced, fetched for display name + email ──────────
    let mut user_gids: HashSet<String> = HashSet::new();
    for m in &project.members {
        if !m.gid.is_empty() {
            user_gids.insert(m.gid.clone());
        }
    }
    for t in &tasks {
        if let Some(a) = &t.assignee {
            if !a.gid.is_empty() {
                user_gids.insert(a.gid.clone());
            }
        }
        if let Some(c) = &t.created_by {
            if !c.gid.is_empty() {
                user_gids.insert(c.gid.clone());
            }
        }
    }
    for stories in stories_by_task.values() {
        for s in stories {
            if let Some(u) = &s.created_by {
                if !u.gid.is_empty() {
                    user_gids.insert(u.gid.clone());
                }
            }
        }
    }
    let mut users: Vec<AsanaUser> = Vec::with_capacity(user_gids.len());
    let mut sorted_gids: Vec<String> = user_gids.into_iter().collect();
    sorted_gids.sort();
    for gid in sorted_gids {
        match get_single::<AsanaUser>(
            client,
            &format!("{base}/users/{gid}?opt_fields=name,email"),
            pat,
        )
        .await
        {
            Ok(u) => {
                budget.keep(&u).map_err(|e| format!("[users] {e}"))?;
                users.push(u);
            }
            // Deactivated/deleted accounts 404 — names survive via the
            // per-comment snapshots; the mapping ladder just won't match.
            Err(e) => warnings.push(format!("user {gid}: lookup failed ({e})")),
        }
    }

    // ── Convert → export ──────────────────────────────────────────────────────
    let data = AsanaProjectData {
        project,
        sections,
        custom_field_settings,
        tasks,
        stories_by_task,
        attachments_by_task,
        users,
    };
    let conv = asana::asana_to_space_export(&data);
    warnings.extend(conv.warnings);
    let mut export = conv.export;

    let filename_by_att: HashMap<String, String> = export
        .attachments
        .iter()
        .map(|a| (a.id.clone(), a.filename.clone()))
        .collect();

    // ── Download attachment bytes (warn-and-skip on failure) ─────────────────
    let mut zw = SpaceExportZip::new(sink);
    let mut downloaded = 0usize;
    let mut size_by_att: HashMap<String, i64> = HashMap::new();
    for (att_id, attachment_gid) in &conv.attachment_urls {
        let Some(filename) = filename_by_att.get(att_id) else {
            warnings.push(format!("attachment {att_id}: no manifest entry; skipped"));
            continue;
        };
        match download_attachment(client, base, pat, attachment_gid).await {
            Ok(bytes) => {
                zw.add_attachment(att_id, filename, &bytes).await?;
                size_by_att.insert(att_id.clone(), bytes.len() as i64);
                downloaded += 1;
            }
            Err(e) => warnings.push(format!(
                "attachment {att_id} (asana gid {attachment_gid}): download failed: {e}"
            )),
        }
    }
    // Backfill real sizes (the listing's `size` can be absent).
    for att in &mut export.attachments {
        if att.size_bytes == 0 {
            if let Some(&size) = size_by_att.get(&att.id) {
                att.size_bytes = size;
            }
        }
    }

    let bytes_written = zw.finish(&export).await?;
    let comment_count: usize = export.items.iter().map(|i| i.comments.len()).sum();
    let summary = format!(
        "Asana import summary:\n\
         \x20 project:         {}\n\
         \x20 sections:        {}\n\
         \x20 tasks:           {}\n\
         \x20 items in export: {}\n\
         \x20 milestones:      {}\n\
         \x20 comments:        {}\n\
         \x20 attachments:     {} in manifest → {} downloaded\n\
         \x20 warnings:        {}",
        export.space.name,
        data.sections.len(),
        data.tasks.len(),
        export.items.len(),
        export.milestones.order.len(),
        comment_count,
        export.attachments.len(),
        downloaded,
        warnings.len(),
    );

    Ok(AsanaImportOutput {
        bytes_written,
        warnings,
        summary,
    })
}

// =============================================================================
// Tests (pure helpers only; no network)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_gid_from_url_variants() {
        // Bare gid.
        assert_eq!(
            project_gid_from_input(" 1205551234567890 "),
            "1205551234567890"
        );
        // Classic URL: /0/{project}/{task} — first numeric segment wins.
        assert_eq!(
            project_gid_from_input("https://app.asana.com/0/1205551234567890/1209998887776665"),
            "1205551234567890"
        );
        assert_eq!(
            project_gid_from_input("https://app.asana.com/0/1205551234567890/list"),
            "1205551234567890"
        );
        // New URL: /1/{workspace}/project/{project}/…
        assert_eq!(
            project_gid_from_input(
                "https://app.asana.com/1/1111222233334444/project/1205551234567890/list/999"
            ),
            "1205551234567890"
        );
        assert_eq!(
            project_gid_from_input("https://app.asana.com/1/11112222/project/12055512?focus=x"),
            "12055512"
        );
        // Unrecognizable input → empty.
        assert_eq!(project_gid_from_input("not a project"), "");
        assert_eq!(project_gid_from_input("https://app.asana.com/0/inbox"), "");
        assert_eq!(project_gid_from_input(""), "");
    }

    #[test]
    fn retry_after_parses_with_default() {
        assert_eq!(retry_after_secs(Some("30")), 30);
        assert_eq!(retry_after_secs(Some(" 5 ")), 5);
        assert_eq!(retry_after_secs(Some("0")), 10, "zero → default");
        assert_eq!(retry_after_secs(Some("soon")), 10);
        assert_eq!(retry_after_secs(None), 10);
    }

    #[test]
    fn page_envelope_decodes_offset_and_terminal() {
        let page: Page<serde_json::Value> = serde_json::from_str(
            r#"{ "data": [{"gid": "1"}], "next_page": { "offset": "tok", "path": "/x", "uri": "https://x" } }"#,
        )
        .unwrap();
        assert_eq!(page.data.len(), 1);
        assert_eq!(
            page.next_page.and_then(|n| n.offset).as_deref(),
            Some("tok")
        );

        // Terminal page: next_page null (and possibly absent).
        let page: Page<serde_json::Value> =
            serde_json::from_str(r#"{ "data": [], "next_page": null }"#).unwrap();
        assert!(page.next_page.is_none());
        let page: Page<serde_json::Value> = serde_json::from_str(r#"{ "data": [] }"#).unwrap();
        assert!(page.next_page.is_none());
    }
}
