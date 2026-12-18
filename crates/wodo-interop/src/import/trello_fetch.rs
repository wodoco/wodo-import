//! Fetch a Trello board over REST and produce an import-wizard ZIP.
//!
//! Sibling of [`crate::import::jira_fetch`]. Four phases: one board call
//! inlining lists/members/custom-field definitions, a `before`-paged cards
//! stream with attachments/checklists/customFieldItems inlined, a
//! `before`-paged `commentCard` actions stream, then authenticated attachment
//! downloads. The
//! pure converter ([`crate::import::convert::trello`]) does all the mapping.
//!
//! Auth: the application API key + a user token, sent as
//! `Authorization: OAuth oauth_consumer_key="{key}", oauth_token="{token}"`
//! on EVERY request — attachment downloads accept nothing else, so the header
//! is used uniformly (and keeps credentials out of URLs/logs).
//!
//! Rate limits: 300 req/10 s per key (shared across all users of the key!)
//! and 100 req/10 s per token. There is no `Retry-After` header; 429 recovery
//! and proactive throttling read the `x-rate-limit-api-{key,token}-*` headers.

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::fetch::{read_attachment, read_text, FetchBudget};
use super::truncate;
use crate::export::package::SpaceExportZip;
use crate::import::convert::trello::{
    self, TrelloBoard, TrelloBoardData, TrelloCard, TrelloCommentAction, TrelloCustomField,
    TrelloLabel, TrelloList, TrelloMember,
};

/// Trello's fixed API host. Overridden only by the in-server mock in tests.
pub const DEFAULT_BASE_URL: &str = "https://api.trello.com";

/// Cards fetched per page. Deliberately below the 1000 max: cards are fat here
/// (attachments/checklists/customFieldItems inlined) and Trello rejects
/// oversized responses outright.
pub const DEFAULT_PAGE_SIZE: usize = 200;

/// Comment actions per page (the API maximum).
const ACTIONS_PAGE_SIZE: usize = 1000;

/// Card fields requested explicitly — the converter's exact input, nothing
/// more. (`dateClosed` is not in Trello's default field set.)
const CARD_FIELDS: &str =
    "name,desc,closed,dateClosed,dateLastActivity,due,start,dueComplete,idList,idLabels,idMembers,idShort,pos";

/// Tuning knobs for a Trello import run.
pub struct TrelloImportOptions {
    /// Board id, shortLink, or full board URL (`https://trello.com/b/…`).
    pub board: String,
    /// API base URL (fixed host in production; the mock in tests).
    pub base_url: String,
    /// Cards fetched per page.
    pub page_size: usize,
}

/// Result of a successful import run (archive already streamed to the sink).
pub struct TrelloImportOutput {
    pub bytes_written: u64,
    pub warnings: Vec<String>,
    pub summary: String,
}

// =============================================================================
// Pure helpers (unit-tested below)
// =============================================================================

/// Extract the board id / shortLink from user input: a full board URL
/// (`https://trello.com/b/{shortLink}/board-name`) or a bare id, either works
/// verbatim in the API path.
pub fn board_id_from_input(input: &str) -> String {
    let s = input.trim();
    if let Some(pos) = s.find("trello.com/b/") {
        let rest = &s[pos + "trello.com/b/".len()..];
        return rest
            .split(['/', '?', '#'])
            .next()
            .unwrap_or(rest)
            .to_string();
    }
    s.trim_matches('/').to_string()
}

/// The uniform auth header value.
fn auth_header_value(key: &str, token: &str) -> String {
    format!("OAuth oauth_consumer_key=\"{key}\", oauth_token=\"{token}\"")
}

/// The `before` cursor for the next page: the smallest id on this page.
/// Trello ids are fixed-width lowercase hex, so string order == numeric order,
/// and `before` filters on the id's embedded creation time exactly.
pub fn next_before_cursor(ids: &[&str]) -> Option<String> {
    ids.iter().min().map(|s| s.to_string())
}

/// Proactive throttle: when either budget is nearly exhausted, sleep one
/// interval instead of running into a 429.
pub fn throttle_wait_ms(
    token_remaining: Option<u64>,
    key_remaining: Option<u64>,
    interval_ms: u64,
) -> Option<u64> {
    let low = |r: Option<u64>| r.is_some_and(|v| v < 10);
    if low(token_remaining) || low(key_remaining) {
        Some(interval_ms)
    } else {
        None
    }
}

/// Wait after a 429, from the rate headers (no `Retry-After` on this API);
/// falls back to one 10 s window.
pub fn rate_limit_wait_ms(interval_ms: Option<u64>) -> u64 {
    interval_ms.unwrap_or(10_000)
}

// =============================================================================
// HTTP plumbing
// =============================================================================

fn header_u64(headers: &reqwest::header::HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// GET a JSON payload with the OAuth header, honoring 429s (bounded retries)
/// and proactively throttling when the remaining budget runs low.
async fn get_json(
    client: &reqwest::Client,
    url: &str,
    key: &str,
    token: &str,
) -> Result<String, String> {
    let auth = auth_header_value(key, token);
    for attempt in 0..6u32 {
        let resp = client
            .get(url)
            .header("Authorization", &auth)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|e| format!("request failed: {e}"))?;

        let status = resp.status();
        let headers = resp.headers().clone();
        if status.as_u16() == 429 {
            let wait = rate_limit_wait_ms(
                header_u64(&headers, "x-rate-limit-api-token-interval-ms")
                    .or_else(|| header_u64(&headers, "x-rate-limit-api-key-interval-ms")),
            );
            tracing::warn!("Trello 429 (attempt {attempt}); sleeping {wait}ms");
            tokio::time::sleep(Duration::from_millis(wait)).await;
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
        if let Some(wait) = throttle_wait_ms(
            header_u64(&headers, "x-rate-limit-api-token-remaining"),
            header_u64(&headers, "x-rate-limit-api-key-remaining"),
            rate_limit_wait_ms(header_u64(&headers, "x-rate-limit-api-token-interval-ms")),
        ) {
            tracing::debug!("Trello rate budget low; throttling {wait}ms");
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
        return Ok(text);
    }
    Err("too many 429 retries".to_string())
}

/// Download an attachment's bytes (same auth header; enforces the size cap).
async fn download_attachment(
    client: &reqwest::Client,
    key: &str,
    token: &str,
    url: &str,
) -> Result<Vec<u8>, String> {
    let auth = auth_header_value(key, token);
    for attempt in 0..6u32 {
        let resp = client
            .get(url)
            .header("Authorization", &auth)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        if status.as_u16() == 429 {
            let wait = rate_limit_wait_ms(header_u64(
                resp.headers(),
                "x-rate-limit-api-token-interval-ms",
            ));
            tracing::warn!("Trello 429 on attachment (attempt {attempt}); sleeping {wait}ms");
            tokio::time::sleep(Duration::from_millis(wait)).await;
            continue;
        }
        if !status.is_success() {
            return Err(format!("HTTP {}", status.as_u16()));
        }
        return read_attachment(resp).await;
    }
    Err("too many 429 retries".to_string())
}

/// The board call's decoded shape: metadata + inlined definitions.
#[derive(Debug, Default, Deserialize, Serialize)]
struct BoardResponse {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    desc: String,
    #[serde(default)]
    lists: Vec<TrelloList>,
    #[serde(default)]
    members: Vec<TrelloMember>,
    #[serde(default, rename = "customFields")]
    custom_fields: Vec<TrelloCustomField>,
}

// =============================================================================
// Orchestration
// =============================================================================

/// Fetch a Trello board and build an import-wizard ZIP.
///
/// `resume` may carry `before` cursors under `"cards"` / `"actions"`;
/// `checkpoint(stream, cursor)` fires after every page so the CLI can persist
/// progress. The server passes an empty map + a no-op.
pub async fn run_trello_import<W: tokio::io::AsyncWrite + Unpin + Send>(
    client: &reqwest::Client,
    sink: W,
    key: &str,
    token: &str,
    opts: &TrelloImportOptions,
    resume: &HashMap<String, String>,
    mut checkpoint: impl FnMut(&str, &str),
) -> Result<TrelloImportOutput, String> {
    let base = opts.base_url.trim_end_matches('/');
    let board_ref = board_id_from_input(&opts.board);
    if board_ref.is_empty() {
        return Err("empty board id/URL".to_string());
    }
    let page_size = opts.page_size.clamp(1, 1000);

    let mut budget = FetchBudget::default();

    // ── Board: metadata + lists + members + custom-field definitions ─────────
    let url = format!(
        "{base}/1/boards/{board_ref}?lists=all&members=all&customFields=true&fields=name,desc"
    );
    let text = get_json(client, &url, key, token)
        .await
        .map_err(|e| format!("[board] {e}"))?;
    let board_resp: BoardResponse =
        serde_json::from_str(&text).map_err(|e| format!("[board] decode: {e}"))?;
    budget
        .keep(&board_resp)
        .map_err(|e| format!("[board] {e}"))?;
    let board_id = board_resp.id.clone();

    // Labels via the dedicated endpoint — the nested variant caps at 50.
    let url = format!("{base}/1/boards/{board_id}/labels?limit=1000");
    let text = get_json(client, &url, key, token)
        .await
        .map_err(|e| format!("[labels] {e}"))?;
    let labels: Vec<TrelloLabel> =
        serde_json::from_str(&text).map_err(|e| format!("[labels] decode: {e}"))?;
    budget.keep(&labels).map_err(|e| format!("[labels] {e}"))?;

    // ── Cards: paged backwards by creation with `before` ─────────────────────
    let mut cards: Vec<TrelloCard> = Vec::new();
    let mut cursor: Option<String> = resume.get("cards").cloned().filter(|c| !c.is_empty());
    loop {
        let mut url = format!(
            "{base}/1/boards/{board_id}/cards?filter=all&attachments=true&checklists=all&customFieldItems=true&limit={page_size}&fields={CARD_FIELDS}"
        );
        if let Some(c) = &cursor {
            url.push_str(&format!("&before={c}"));
        }
        let text = get_json(client, &url, key, token)
            .await
            .map_err(|e| format!("[cards] {e}"))?;
        let page: Vec<TrelloCard> =
            serde_json::from_str(&text).map_err(|e| format!("[cards] decode: {e}"))?;
        budget.keep(&page).map_err(|e| format!("[cards] {e}"))?;
        if page.is_empty() {
            break;
        }
        let ids: Vec<&str> = page.iter().map(|c| c.id.as_str()).collect();
        cursor = next_before_cursor(&ids);
        if let Some(c) = &cursor {
            checkpoint("cards", c);
        }
        let got = page.len();
        cards.extend(page);
        tracing::debug!("[cards] +{got} (total {})", cards.len());
        if got < page_size {
            break;
        }
    }

    // ── Comments: board-level commentCard actions, same paging ───────────────
    let mut comment_actions: Vec<TrelloCommentAction> = Vec::new();
    let mut cursor: Option<String> = resume.get("actions").cloned().filter(|c| !c.is_empty());
    loop {
        let mut url = format!(
            "{base}/1/boards/{board_id}/actions?filter=commentCard&limit={ACTIONS_PAGE_SIZE}"
        );
        if let Some(c) = &cursor {
            url.push_str(&format!("&before={c}"));
        }
        let text = get_json(client, &url, key, token)
            .await
            .map_err(|e| format!("[actions] {e}"))?;
        let page: Vec<TrelloCommentAction> =
            serde_json::from_str(&text).map_err(|e| format!("[actions] decode: {e}"))?;
        budget.keep(&page).map_err(|e| format!("[actions] {e}"))?;
        if page.is_empty() {
            break;
        }
        let ids: Vec<&str> = page.iter().map(|a| a.id.as_str()).collect();
        cursor = next_before_cursor(&ids);
        if let Some(c) = &cursor {
            checkpoint("actions", c);
        }
        let got = page.len();
        comment_actions.extend(page);
        tracing::debug!("[actions] +{got} (total {})", comment_actions.len());
        if got < ACTIONS_PAGE_SIZE {
            break;
        }
    }

    // ── Convert → export ──────────────────────────────────────────────────────
    let data = TrelloBoardData {
        board: TrelloBoard {
            id: board_resp.id,
            name: board_resp.name,
            desc: board_resp.desc,
        },
        lists: board_resp.lists,
        labels,
        members: board_resp.members,
        custom_fields: board_resp.custom_fields,
        cards,
        comment_actions,
    };
    let conv = trello::trello_to_space_export(&data);
    let mut warnings = conv.warnings;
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
    for (att_id, url) in &conv.attachment_urls {
        let Some(filename) = filename_by_att.get(att_id) else {
            warnings.push(format!("attachment {att_id}: no manifest entry; skipped"));
            continue;
        };
        match download_attachment(client, key, token, url).await {
            Ok(bytes) => {
                zw.add_attachment(att_id, filename, &bytes).await?;
                size_by_att.insert(att_id.clone(), bytes.len() as i64);
                downloaded += 1;
            }
            Err(e) => warnings.push(format!("attachment {att_id} ({url}): download failed: {e}")),
        }
    }
    // Backfill real sizes (the inline attachment payload's `bytes` can be null).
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
        "Trello import summary:\n\
         \x20 board:           {}\n\
         \x20 lists:           {}\n\
         \x20 cards:           {}\n\
         \x20 items in export: {}\n\
         \x20 comments:        {}\n\
         \x20 attachments:     {} in manifest → {} downloaded\n\
         \x20 warnings:        {}",
        export.space.name,
        data.lists.len(),
        data.cards.len(),
        export.items.len(),
        comment_count,
        export.attachments.len(),
        downloaded,
        warnings.len(),
    );

    Ok(TrelloImportOutput {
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
    fn board_id_from_url_variants() {
        assert_eq!(
            board_id_from_input("https://trello.com/b/T5ecY1Qo/wodo-import-test-board"),
            "T5ecY1Qo"
        );
        assert_eq!(
            board_id_from_input("https://trello.com/b/T5ecY1Qo"),
            "T5ecY1Qo"
        );
        assert_eq!(
            board_id_from_input("https://trello.com/b/T5ecY1Qo?filter=open"),
            "T5ecY1Qo"
        );
        assert_eq!(board_id_from_input("  T5ecY1Qo "), "T5ecY1Qo");
        assert_eq!(
            board_id_from_input("6a4c2cab27dd01646e145fa1"),
            "6a4c2cab27dd01646e145fa1"
        );
    }

    #[test]
    fn before_cursor_is_smallest_id() {
        // Trello ids are fixed-width hex: string min == oldest.
        assert_eq!(
            next_before_cursor(&["6a4c2cb8", "6a4c2ca1", "6a4c2cff"]),
            Some("6a4c2ca1".to_string())
        );
        assert_eq!(next_before_cursor(&[]), None);
    }

    #[test]
    fn throttle_only_when_budget_low() {
        assert_eq!(throttle_wait_ms(Some(90), Some(250), 10_000), None);
        assert_eq!(throttle_wait_ms(Some(5), Some(250), 10_000), Some(10_000));
        assert_eq!(throttle_wait_ms(Some(90), Some(3), 10_000), Some(10_000));
        // Absent headers (e.g. the mock) never throttle.
        assert_eq!(throttle_wait_ms(None, None, 10_000), None);
    }

    #[test]
    fn rate_wait_defaults_to_one_window() {
        assert_eq!(rate_limit_wait_ms(Some(7_000)), 7_000);
        assert_eq!(rate_limit_wait_ms(None), 10_000);
    }
}
