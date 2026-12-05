// SPDX-License-Identifier: AGPL-3.0-only
//! OpenAI-compatible and Azure `OpenAI` embeddings HTTP client, shared by the
//! companions that embed text: `pgokf-embed` (concept bodies, in bulk) and
//! `pgokf-web` (a search query, for semantic and hybrid search). Enabled by
//! the `embeddings` feature so companions that never embed do not link an HTTP
//! client.
//!
//! Speaks the `POST {endpoint}/v1/embeddings` protocol shared by `OpenAI`,
//! `Azure OpenAI` (`/openai/deployments/<deployment>/embeddings?api-version=...`),
//! local `text-embeddings-inference` / `llama.cpp` servers, and any other
//! OpenAI-compatible service. The endpoint, model, and API key are all injected
//! by the caller (from CLI/env) and are never stored server-side.

use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::RETRY_AFTER;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};

/// Bounded network timeouts so a stalled embeddings server cannot hang
/// `pgokf-embed` shutdown or tie up `pgokf-web` search slots indefinitely.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_mins(1);
/// Hard ceiling on a single response body (16 MiB) and error diagnostic snippet.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 4 * 1024;
/// Bounded retry policy for transient 429/5xx or transport errors.
const MAX_RETRIES: u32 = 3;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

/// Typed error for non-retryable HTTP `400 Bad Request` responses (such as
/// token-length overflow on one document in a batch), allowing bulk callers
/// like `pgokf-embed` to isolate a poison-pill item cleanly.
#[derive(Debug)]
pub struct BadRequestError(pub String);

impl fmt::Display for BadRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadRequestError {}

/// Whether an error chain originated from an HTTP 400 response.
#[must_use]
pub fn is_bad_request(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<BadRequestError>().is_some())
}

/// A configured client for one OpenAI-compatible or Azure `OpenAI` embeddings
/// endpoint.
///
/// Holds the resolved request URL, the model name, an optional API key, and an
/// optional Matryoshka `dimensions` override. Secrets live only in this
/// process's memory - never written to `PostgreSQL` or logged.
pub struct EmbeddingsClient {
    http: Client,
    url: String,
    model: String,
    api_key: Option<String>,
    use_azure_api_key_header: bool,
    dimensions: Option<usize>,
}

/// The request body for `POST /v1/embeddings` (or Azure deployment embeddings).
#[derive(Debug, Serialize)]
struct EmbeddingsRequest<'a> {
    model: &'a str,
    input: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

/// The response body from an embeddings endpoint.
#[derive(Debug, Deserialize)]
struct EmbeddingsResponse {
    data: Vec<EmbeddingDatum>,
}

/// One embedding entry in the response, tagged with the index of the input it
/// corresponds to.
#[derive(Debug, Deserialize)]
struct EmbeddingDatum {
    index: usize,
    embedding: Vec<f32>,
}

impl EmbeddingsClient {
    /// Build a client.
    ///
    /// `endpoint` accepts:
    /// - a server base URL (e.g. `https://api.openai.com` or `http://127.0.0.1:8080`)
    ///   → appends `/v1/embeddings` (or `/embeddings` when already ending in `/v1`),
    /// - a full embeddings URL (ending in `/embeddings` or an Azure `OpenAI`
    ///   `/openai/deployments/<deployment>/embeddings?api-version=...` URL)
    ///   → used verbatim.
    ///
    /// For Azure `OpenAI` hosts (`*.openai.azure.com` or
    /// `*.cognitiveservices.azure.com` deployment endpoints), API keys are sent
    /// via the `api-key` header unless the key is a 3-part JWT (Entra ID bearer
    /// token), in which case `Authorization: Bearer` is used.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be constructed.
    pub fn new(endpoint: &str, model: String, api_key: Option<String>) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("failed to build the HTTP client")?;
        let url = resolve_embeddings_url(endpoint);
        let use_azure_api_key_header =
            is_azure_openai_url(&url) && api_key.as_deref().is_some_and(|key| !looks_like_jwt(key));
        Ok(Self {
            http,
            url,
            model,
            api_key,
            use_azure_api_key_header,
            dimensions: None,
        })
    }

    /// Request truncated output vectors of `dimensions` width (Matryoshka
    /// embeddings, e.g. 1536 or 1024 on `text-embedding-3-large` to stay under
    /// pgvector's 2000-dimension HNSW cap).
    #[must_use]
    pub fn with_dimensions(mut self, dimensions: Option<usize>) -> Self {
        self.dimensions = dimensions;
        self
    }

    /// Embed a batch of input strings, returning one vector per input in the
    /// same order as `inputs`.
    ///
    /// Retries transient transport failures, HTTP `429 Too Many Requests`, and
    /// `502`/`503`/`504` up to [`MAX_RETRIES`] times with exponential backoff
    /// honoring `Retry-After`.
    ///
    /// # Errors
    ///
    /// Returns an error on transport failure, a non-success HTTP status, a
    /// malformed or non-finite response body, or a response whose entry count
    /// or indices do not line up with the request.
    pub async fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        let request = EmbeddingsRequest {
            model: &self.model,
            input: inputs,
            dimensions: self.dimensions,
        };

        let mut attempt: u32 = 0;
        loop {
            let mut builder = self.http.post(&self.url).json(&request);
            if let Some(api_key) = &self.api_key {
                if self.use_azure_api_key_header {
                    builder = builder.header("api-key", api_key);
                } else {
                    builder = builder.bearer_auth(api_key);
                }
            }

            let response = match builder.send().await {
                Ok(resp) => resp,
                Err(error) => {
                    if attempt < MAX_RETRIES && (error.is_timeout() || error.is_connect()) {
                        attempt += 1;
                        tokio::time::sleep(backoff_delay(attempt, None)).await;
                        continue;
                    }
                    return Err(error).with_context(|| format!("POST {} failed", self.url));
                }
            };

            let status = response.status();
            if status == StatusCode::TOO_MANY_REQUESTS
                || status == StatusCode::BAD_GATEWAY
                || status == StatusCode::SERVICE_UNAVAILABLE
                || status == StatusCode::GATEWAY_TIMEOUT
            {
                let retry_after = parse_retry_after(response.headers().get(RETRY_AFTER));
                let snippet = read_bounded_text(response, MAX_ERROR_BYTES).await;
                if attempt < MAX_RETRIES {
                    attempt += 1;
                    tokio::time::sleep(backoff_delay(attempt, retry_after)).await;
                    continue;
                }
                bail!("embeddings endpoint returned HTTP {status} after retries: {snippet}");
            }

            if !status.is_success() {
                let snippet = read_bounded_text(response, MAX_ERROR_BYTES).await;
                if status == StatusCode::BAD_REQUEST {
                    return Err(anyhow::Error::new(BadRequestError(format!(
                        "embeddings endpoint returned HTTP {status}: {snippet}"
                    ))));
                }
                bail!("embeddings endpoint returned HTTP {status}: {snippet}");
            }

            let bytes = read_bounded_bytes(response, MAX_RESPONSE_BYTES)
                .await
                .context("failed to read the embeddings response body")?;
            let parsed: EmbeddingsResponse = serde_json::from_slice(&bytes)
                .context("failed to decode the embeddings response body")?;

            return Self::order_by_index(parsed.data, inputs.len());
        }
    }

    /// Reassemble the response entries into input order, validating that every
    /// index appears exactly once and every float is finite.
    fn order_by_index(data: Vec<EmbeddingDatum>, expected: usize) -> Result<Vec<Vec<f32>>> {
        if data.len() != expected {
            bail!(
                "embeddings endpoint returned {} vector(s) for {} input(s)",
                data.len(),
                expected,
            );
        }

        let mut ordered: Vec<Option<Vec<f32>>> = (0..expected).map(|_| None).collect();
        for datum in data {
            if let Some((pos, value)) = datum
                .embedding
                .iter()
                .enumerate()
                .find(|(_, v)| !v.is_finite())
            {
                bail!(
                    "embeddings endpoint returned non-finite float ({value}) at index {} element {pos}",
                    datum.index
                );
            }
            let slot = ordered
                .get_mut(datum.index)
                .with_context(|| format!("response index {} is out of range", datum.index))?;
            if slot.is_some() {
                bail!(
                    "embeddings endpoint returned a duplicate index {}",
                    datum.index
                );
            }
            *slot = Some(datum.embedding);
        }

        ordered
            .into_iter()
            .enumerate()
            .map(|(index, slot)| {
                slot.with_context(|| format!("embeddings response is missing index {index}"))
            })
            .collect()
    }
}

fn resolve_embeddings_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    let path_without_query = trimmed.split('?').next().unwrap_or(trimmed);
    if path_without_query.ends_with("/embeddings") || trimmed.contains("/openai/deployments/") {
        trimmed.to_owned()
    } else if path_without_query.ends_with("/v1") {
        format!("{trimmed}/embeddings")
    } else {
        format!("{trimmed}/v1/embeddings")
    }
}

fn is_azure_openai_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains(".openai.azure.com/")
        || (lower.contains(".cognitiveservices.azure.com/")
            && lower.contains("/openai/deployments/"))
}

fn looks_like_jwt(token: &str) -> bool {
    let mut parts = token.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None) if !a.is_empty() && !b.is_empty() && !c.is_empty()
    )
}

fn parse_retry_after(header: Option<&reqwest::header::HeaderValue>) -> Option<Duration> {
    let raw = header?.to_str().ok()?.trim();
    let secs: u64 = raw.parse().ok()?;
    Some(Duration::from_secs(secs).min(MAX_RETRY_DELAY))
}

fn backoff_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    if let Some(delay) = retry_after {
        return delay;
    }
    let exp = 1_u64.checked_shl(attempt.saturating_sub(1)).unwrap_or(16);
    Duration::from_secs(exp.min(MAX_RETRY_DELAY.as_secs()))
}

async fn read_bounded_bytes(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && usize::try_from(len).is_ok_and(|n| n > limit)
    {
        bail!("embeddings response body exceeds the {limit}-byte ceiling");
    }
    let mut out = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if out.len().saturating_add(chunk.len()) > limit {
            bail!("embeddings response body exceeds the {limit}-byte ceiling");
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn read_bounded_text(mut response: reqwest::Response, limit: usize) -> String {
    let mut out = Vec::new();
    let mut truncated = false;
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = limit.saturating_sub(out.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        if chunk.len() > remaining {
            out.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        out.extend_from_slice(&chunk);
    }
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if truncated {
        text.push_str("... [truncated]");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_by_index_reorders_shuffled_entries() {
        // Arrange: two entries returned out of order.
        let data = vec![
            EmbeddingDatum {
                index: 1,
                embedding: vec![2.0, 2.0],
            },
            EmbeddingDatum {
                index: 0,
                embedding: vec![1.0, 1.0],
            },
        ];

        // Act
        let ordered = EmbeddingsClient::order_by_index(data, 2).expect("reordering succeeds");

        // Assert: input order is restored.
        assert_eq!(ordered, vec![vec![1.0, 1.0], vec![2.0, 2.0]]);
    }

    #[test]
    fn order_by_index_rejects_a_count_mismatch() {
        let data = vec![EmbeddingDatum {
            index: 0,
            embedding: vec![1.0],
        }];
        assert!(EmbeddingsClient::order_by_index(data, 2).is_err());
    }

    #[test]
    fn order_by_index_rejects_a_duplicate_index() {
        let data = vec![
            EmbeddingDatum {
                index: 0,
                embedding: vec![1.0],
            },
            EmbeddingDatum {
                index: 0,
                embedding: vec![9.0],
            },
        ];
        assert!(EmbeddingsClient::order_by_index(data, 2).is_err());
    }

    #[test]
    fn order_by_index_rejects_non_finite_floats() {
        let data = vec![EmbeddingDatum {
            index: 0,
            embedding: vec![1.0, f32::NAN],
        }];
        assert!(EmbeddingsClient::order_by_index(data, 1).is_err());
    }

    #[test]
    fn resolve_embeddings_url_supports_openai_v1_and_azure_deployments() {
        assert_eq!(
            resolve_embeddings_url("https://api.openai.com"),
            "https://api.openai.com/v1/embeddings"
        );
        assert_eq!(
            resolve_embeddings_url("https://api.openai.com/v1/"),
            "https://api.openai.com/v1/embeddings"
        );
        let azure = "https://acme.openai.azure.com/openai/deployments/embed-3/embeddings?api-version=2024-06-01";
        assert_eq!(resolve_embeddings_url(azure), azure);
        assert!(is_azure_openai_url(azure));
        assert!(!looks_like_jwt("azure-api-key-hex"));
        assert!(looks_like_jwt("eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxIn0.sig"));
    }
}
