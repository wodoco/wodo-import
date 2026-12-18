//! Reading from a tracker within limits, shared by the fetchers.
//!
//! A response is capped while it is read, since its declared length is optional
//! and the host may be one the user chose. What a fetch keeps is capped too, so
//! a project that is too large fails while it is being fetched.

use serde::Serialize;

use super::limits::count_values;
use super::MAX_ATTACHMENT_BYTES;

const MB: u64 = 1024 * 1024;

/// Cap on one response other than an attachment
const MAX_RESPONSE_BYTES: u64 = 32 * MB;

/// Cap on the JSON values in one response. Parsed, a small value takes far more
/// memory than it has bytes.
const MAX_RESPONSE_VALUES: usize = 500_000;

/// Cap on what one fetch keeps in memory, as estimated by [`FetchBudget`]. The
/// estimate for a Jira project is close to the size of its data.json, which is
/// limited to 128 MB; the margin is for projects that shrink in the conversion.
const MAX_FETCH_BYTES: usize = 192 * MB as usize;

/// Estimated memory for a value beyond its JSON text
const VALUE_OVERHEAD: usize = 24;

/// Read a response body as text.
pub(crate) async fn read_text(resp: reqwest::Response) -> Result<String, String> {
    let success = resp.status().is_success();
    let body = read_capped(resp, MAX_RESPONSE_BYTES).await?;
    if success && count_values(&body) > MAX_RESPONSE_VALUES {
        return Err(format!(
            "the response holds more than {MAX_RESPONSE_VALUES} values"
        ));
    }
    Ok(String::from_utf8(body)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// Read an attachment, up to the size an import takes.
pub(crate) async fn read_attachment(resp: reqwest::Response) -> Result<Vec<u8>, String> {
    read_capped(resp, MAX_ATTACHMENT_BYTES).await
}

async fn read_capped(mut resp: reqwest::Response, max: u64) -> Result<Vec<u8>, String> {
    let too_large = || format!("the response is larger than {} MB", max / MB);
    if resp.content_length().is_some_and(|len| len > max) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| format!("read body: {e}"))? {
        if (body.len() + chunk.len()) as u64 > max {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Adds up what a fetch keeps. It counts the decoded records, not the responses
/// they came from: those are mostly fields that no converter reads.
#[derive(Default)]
pub(crate) struct FetchBudget {
    used: usize,
}

impl FetchBudget {
    /// Count `records` as kept for the rest of the fetch.
    pub(crate) fn keep<T: Serialize>(&mut self, records: &T) -> Result<(), String> {
        let json = serde_json::to_vec(records).map_err(|e| format!("measure records: {e}"))?;
        self.used += json.len() + VALUE_OVERHEAD * count_values(&json);
        if self.used > MAX_FETCH_BYTES {
            return Err("the project is too large to import".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A response from a server that declares no length and sends `body` over
    /// and over until `total` bytes or the client hangs up.
    async fn response(body: &'static [u8], total: usize) -> reqwest::Response {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0; 4096]).await;
            let _ = socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
            let block = body.repeat((64 * 1024 / body.len()).max(1));
            let mut left = total;
            while left > 0 {
                let n = left.min(block.len());
                if socket.write_all(&block[..n]).await.is_err() {
                    return;
                }
                left -= n;
            }
        });
        reqwest::get(url).await.unwrap()
    }

    #[tokio::test]
    async fn bodies_without_a_length_are_capped() {
        let error = read_text(response(b" ", usize::MAX).await)
            .await
            .unwrap_err();
        assert!(error.contains("32 MB"), "{error}");
        let error = read_attachment(response(b" ", usize::MAX).await)
            .await
            .unwrap_err();
        assert!(error.contains("50 MB"), "{error}");
        let size = MAX_ATTACHMENT_BYTES as usize;
        let body = read_attachment(response(b" ", size).await).await.unwrap();
        assert_eq!(body.len(), size);
    }

    #[tokio::test]
    async fn responses_of_many_small_values_are_refused() {
        let error = read_text(response(b"{},", 3_000_000).await)
            .await
            .unwrap_err();
        assert!(error.contains("values"), "{error}");
        assert_eq!(read_text(response(b"abc", 3).await).await.unwrap(), "abc");
    }

    #[test]
    fn the_budget_adds_up_over_pages() {
        let mut budget = FetchBudget::default();
        let page = vec!["x".repeat(1000); 100_000];
        budget.keep(&page).unwrap();
        assert!(budget.keep(&page).unwrap_err().contains("too large"));
    }
}
