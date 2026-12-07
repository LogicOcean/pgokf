// SPDX-License-Identifier: AGPL-3.0-only
//! OpenAI-compatible, Azure `OpenAI`, and Microsoft Foundry embeddings HTTP
//! client, shared by the companions that embed text: `pgokf-embed` (concept
//! bodies, in bulk) and `pgokf-web` (a search query, for semantic and hybrid
//! search, plus optional update-driven catalog reconciliation). Enabled by the
//! `embeddings` feature so companions that never embed do not link an HTTP
//! client.
//!
//! Speaks the `POST {endpoint}/v1/embeddings` protocol shared by `OpenAI`,
//! `Azure OpenAI` / Microsoft Foundry
//! (`/openai/deployments/<deployment>/embeddings?api-version=...` or
//! `/openai/v1/embeddings`), local `text-embeddings-inference` / `llama.cpp`
//! servers, and any other OpenAI-compatible service. Supports static API keys,
//! Entra ID bearer tokens, and native Azure Managed Identity (Azure Container
//! Apps `IDENTITY_ENDPOINT` / `IDENTITY_HEADER` and IMDS). Secrets and tokens
//! live only in process memory and are never stored server-side or logged.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use reqwest::header::RETRY_AFTER;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

/// Default Azure Entra ID resource audience for Microsoft Foundry and Azure
/// `OpenAI` Cognitive Services endpoints.
pub const AZURE_COGNITIVE_SERVICES_RESOURCE: &str = "https://cognitiveservices.azure.com";

/// Bounded network timeouts so a stalled embeddings server cannot hang
/// `pgokf-embed` shutdown or tie up `pgokf-web` search slots indefinitely.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_mins(1);
const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard ceiling on a single response body (16 MiB), token response (64 KiB),
/// and error diagnostic snippet (4 KiB).
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOKEN_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_ERROR_BYTES: usize = 4 * 1024;
/// Bounded retry policy for transient 429/5xx or transport errors.
const MAX_RETRIES: u32 = 3;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
/// Refresh cached Managed Identity tokens before they expire.
const TOKEN_REFRESH_MARGIN: Duration = Duration::from_mins(2);
/// Conservative fallback TTL if a token endpoint omits expiry metadata.
const DEFAULT_TOKEN_TTL: Duration = Duration::from_mins(5);
/// Standard Azure VM / AKS IMDS token endpoint when `IDENTITY_ENDPOINT` is
/// not injected (as in Azure Container Apps / App Service).
const AZURE_IMDS_TOKEN_URL: &str = "http://169.254.169.254/metadata/identity/oauth2/token";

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

/// Authentication strategy for an embeddings endpoint.
#[derive(Clone, PartialEq, Eq)]
pub enum EmbedAuth {
    /// No authentication header (e.g. local Ollama / TEI / llama.cpp).
    None,
    /// Static API key or pre-minted bearer JWT.
    ApiKey(String),
    /// Native Azure Managed Identity (Entra ID) bearer token minted from Azure
    /// Container Apps (`IDENTITY_ENDPOINT` + `IDENTITY_HEADER`) or Azure IMDS.
    AzureManagedIdentity {
        /// Optional User-Assigned Managed Identity client ID (recommended when
        /// an app has multiple identities attached).
        client_id: Option<String>,
        /// Target Entra resource URI (defaults to
        /// [`AZURE_COGNITIVE_SERVICES_RESOURCE`]).
        resource: String,
    },
}

impl fmt::Debug for EmbedAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("EmbedAuth::None"),
            Self::ApiKey(_) => f.write_str("EmbedAuth::ApiKey(<redacted>)"),
            Self::AzureManagedIdentity {
                client_id,
                resource,
            } => f
                .debug_struct("EmbedAuth::AzureManagedIdentity")
                .field("client_id", client_id)
                .field("resource", resource)
                .finish(),
        }
    }
}

impl EmbedAuth {
    /// Resolve authentication from CLI / environment values.
    ///
    /// Supported `mode` values (case-insensitive):
    /// - `None` or `"auto"`: selects `ApiKey` when `api_key` is set,
    ///   `AzureManagedIdentity` when `azure_client_id` is set, or `None` when
    ///   neither is set (refuses setting both).
    /// - `"none"`: unauthenticated (refuses `api_key` or `azure_client_id`).
    /// - `"api-key"` / `"apikey"` / `"bearer"`: requires `api_key` and refuses
    ///   `azure_client_id`.
    /// - `"azure-managed-identity"` / `"azure-mi"` / `"managed-identity"` /
    ///   `"entra"`: uses Azure Managed Identity (optional `azure_client_id`),
    ///   refuses `api_key`.
    ///
    /// # Errors
    ///
    /// Returns an error if `mode` is unrecognized or combined with conflicting
    /// credentials.
    pub fn from_config(
        mode: Option<&str>,
        api_key: Option<String>,
        azure_client_id: Option<String>,
    ) -> Result<Self> {
        let normalized = mode
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_ascii_lowercase);

        match normalized.as_deref() {
            None | Some("auto") => match (api_key, azure_client_id) {
                (Some(_), Some(_)) => bail!(
                    "cannot set both an embeddings API key (OKF_EMBED_API_KEY) and an Azure \
                     Managed Identity client ID (OKF_EMBED_AZURE_CLIENT_ID); choose one"
                ),
                (Some(key), None) => Ok(Self::ApiKey(key)),
                (None, Some(client_id)) => Ok(Self::AzureManagedIdentity {
                    client_id: Some(client_id),
                    resource: AZURE_COGNITIVE_SERVICES_RESOURCE.to_owned(),
                }),
                (None, None) => Ok(Self::None),
            },
            Some("none") => {
                if api_key.is_some() || azure_client_id.is_some() {
                    bail!(
                        "embeddings auth mode 'none' cannot be combined with OKF_EMBED_API_KEY \
                         or OKF_EMBED_AZURE_CLIENT_ID"
                    );
                }
                Ok(Self::None)
            }
            Some("api-key" | "apikey" | "bearer") => {
                if azure_client_id.is_some() {
                    bail!(
                        "embeddings auth mode 'api-key' cannot be combined with \
                         OKF_EMBED_AZURE_CLIENT_ID"
                    );
                }
                let key = api_key.context(
                    "embeddings auth mode 'api-key' requires --embed-api-key / OKF_EMBED_API_KEY",
                )?;
                Ok(Self::ApiKey(key))
            }
            Some("azure-managed-identity" | "azure-mi" | "managed-identity" | "entra") => {
                if api_key.is_some() {
                    bail!(
                        "embeddings auth mode 'azure-managed-identity' cannot be combined with \
                         OKF_EMBED_API_KEY"
                    );
                }
                Ok(Self::AzureManagedIdentity {
                    client_id: azure_client_id,
                    resource: AZURE_COGNITIVE_SERVICES_RESOURCE.to_owned(),
                })
            }
            Some(other) => bail!(
                "unknown embeddings auth mode '{other}'; expected one of: auto, none, api-key, \
                 azure-managed-identity"
            ),
        }
    }
}

#[derive(Clone)]
struct CachedToken {
    access_token: String,
    refresh_at: Instant,
}

#[derive(Clone)]
struct TokenEndpointOverride {
    url: String,
    header_name: String,
    header_value: String,
    api_version: String,
}

/// A configured client for one OpenAI-compatible, Azure `OpenAI`, or Microsoft
/// Foundry embeddings endpoint.
///
/// Holds the resolved request URL, the model name, the authentication mode, and
/// an optional Matryoshka `dimensions` override. Secrets and minted tokens live
/// only in this process's memory - never written to `PostgreSQL` or logged.
#[derive(Clone)]
pub struct EmbeddingsClient {
    http: Client,
    url: String,
    model: String,
    auth: EmbedAuth,
    use_azure_api_key_header: bool,
    dimensions: Option<usize>,
    token_cache: Arc<RwLock<Option<CachedToken>>>,
    token_override: Option<TokenEndpointOverride>,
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

/// The JSON body returned by Azure MSI / IMDS token endpoints.
#[derive(Deserialize)]
struct AzureTokenResponse {
    access_token: String,
    #[serde(default)]
    expires_on: Option<serde_json::Value>,
    #[serde(default)]
    expires_in: Option<serde_json::Value>,
}

impl EmbeddingsClient {
    /// Build a client with optional static API key / bearer token
    /// authentication.
    ///
    /// `endpoint` accepts:
    /// - a server base URL (e.g. `https://api.openai.com` or `http://127.0.0.1:8080`)
    ///   -> appends `/v1/embeddings` (or `/embeddings` when already ending in `/v1`),
    /// - a full embeddings URL (ending in `/embeddings` or an Azure `OpenAI` /
    ///   Foundry `/openai/deployments/<deployment>/embeddings?api-version=...` URL)
    ///   -> used verbatim.
    ///
    /// For Azure `OpenAI` / Foundry hosts (`*.openai.azure.com`,
    /// `*.cognitiveservices.azure.com`, `*.services.ai.azure.com`), static API
    /// keys are sent via the `api-key` header unless the key is a 3-part JWT
    /// (Entra ID bearer token), in which case `Authorization: Bearer` is used.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be constructed.
    pub fn new(endpoint: &str, model: String, api_key: Option<String>) -> Result<Self> {
        let auth = match api_key {
            Some(key) => EmbedAuth::ApiKey(key),
            None => EmbedAuth::None,
        };
        Self::with_auth(endpoint, model, auth)
    }

    /// Build a client with an explicit [`EmbedAuth`] strategy (including native
    /// Azure Managed Identity for Microsoft Foundry).
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be constructed.
    pub fn with_auth(endpoint: &str, model: String, auth: EmbedAuth) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("failed to build the HTTP client")?;
        let url = resolve_embeddings_url(endpoint);
        let use_azure_api_key_header = matches!(&auth, EmbedAuth::ApiKey(key) if is_azure_openai_url(&url) && !looks_like_jwt(key));
        Ok(Self {
            http,
            url,
            model,
            auth,
            use_azure_api_key_header,
            dimensions: None,
            token_cache: Arc::new(RwLock::new(None)),
            token_override: None,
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

    /// The configured model name.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The configured Matryoshka output dimensions, if any.
    #[must_use]
    pub fn dimensions(&self) -> Option<usize> {
        self.dimensions
    }

    /// Embed a batch of input strings, returning one vector per input in the
    /// same order as `inputs`.
    ///
    /// Retries transient transport failures, HTTP `429 Too Many Requests`, and
    /// `502`/`503`/`504` up to [`MAX_RETRIES`] times with exponential backoff
    /// honoring `Retry-After`. Under [`EmbedAuth::AzureManagedIdentity`], a
    /// cached token that returns HTTP `401 Unauthorized` is invalidated and
    /// refreshed once.
    ///
    /// # Errors
    ///
    /// Returns an error on transport failure, token acquisition failure, a
    /// non-success HTTP status, a malformed or non-finite response body, or a
    /// response whose entry count or indices do not line up with the request.
    pub async fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        let request = EmbeddingsRequest {
            model: &self.model,
            input: inputs,
            dimensions: self.dimensions,
        };

        let mut attempt: u32 = 0;
        let mut refreshed_after_401 = false;
        loop {
            let mut builder = self.http.post(&self.url).json(&request);
            let mut used_mi_token: Option<String> = None;
            match &self.auth {
                EmbedAuth::None => {}
                EmbedAuth::ApiKey(api_key) => {
                    if self.use_azure_api_key_header {
                        builder = builder.header("api-key", api_key);
                    } else {
                        builder = builder.bearer_auth(api_key);
                    }
                }
                EmbedAuth::AzureManagedIdentity {
                    client_id,
                    resource,
                } => {
                    let token = self
                        .azure_mi_token(client_id.as_deref(), resource)
                        .await
                        .context("acquiring Azure Managed Identity token for embeddings")?;
                    builder = builder.bearer_auth(&token);
                    used_mi_token = Some(token);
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
            if status == StatusCode::UNAUTHORIZED
                && matches!(self.auth, EmbedAuth::AzureManagedIdentity { .. })
                && !refreshed_after_401
            {
                refreshed_after_401 = true;
                if let Some(stale) = used_mi_token.as_deref() {
                    self.evict_stale_token(stale).await;
                }
                continue;
            }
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

    /// Return a cached Azure Managed Identity bearer token or fetch a fresh
    /// one from Azure Container Apps (`IDENTITY_ENDPOINT` + `IDENTITY_HEADER`)
    /// or Azure IMDS.
    async fn azure_mi_token(&self, client_id: Option<&str>, resource: &str) -> Result<String> {
        let now = Instant::now();
        {
            let guard = self.token_cache.read().await;
            if let Some(cached) = guard.as_ref()
                && now < cached.refresh_at
            {
                return Ok(cached.access_token.clone());
            }
        }

        let mut guard = self.token_cache.write().await;
        if let Some(cached) = guard.as_ref()
            && Instant::now() < cached.refresh_at
        {
            return Ok(cached.access_token.clone());
        }

        let fresh = self.fetch_azure_mi_token(client_id, resource).await?;
        let token = fresh.access_token.clone();
        *guard = Some(fresh);
        Ok(token)
    }

    /// Evict the cached token only if it still equals `stale`, so a concurrent
    /// task that already minted a fresher token is not evicted by an older 401.
    async fn evict_stale_token(&self, stale: &str) {
        let mut guard = self.token_cache.write().await;
        if guard
            .as_ref()
            .is_some_and(|cached| cached.access_token == stale)
        {
            *guard = None;
        }
    }

    async fn fetch_azure_mi_token(
        &self,
        client_id: Option<&str>,
        resource: &str,
    ) -> Result<CachedToken> {
        let (endpoint_url, header_name, header_value, api_version) = self.resolve_token_endpoint();

        let mut url = format!(
            "{endpoint_url}{}api-version={}&resource={}",
            if endpoint_url.contains('?') { '&' } else { '?' },
            percent_encode_query(&api_version),
            percent_encode_query(resource),
        );
        if let Some(cid) = client_id.map(str::trim).filter(|c| !c.is_empty()) {
            url.push_str("&client_id=");
            url.push_str(&percent_encode_query(cid));
        }

        let mut attempt: u32 = 0;
        let response = loop {
            let response = match self
                .http
                .get(&url)
                .timeout(TOKEN_REQUEST_TIMEOUT)
                .header(&header_name, &header_value)
                .send()
                .await
            {
                Ok(resp) => resp,
                Err(error) => {
                    if attempt < MAX_RETRIES && (error.is_timeout() || error.is_connect()) {
                        attempt += 1;
                        tokio::time::sleep(backoff_delay(attempt, None)).await;
                        continue;
                    }
                    return Err(error)
                        .context("calling Azure Managed Identity token endpoint failed");
                }
            };

            let status = response.status();
            if is_transient_msi_status(status) {
                let retry_after = parse_retry_after(response.headers().get(RETRY_AFTER));
                let snippet = read_bounded_text(response, MAX_ERROR_BYTES).await;
                if attempt < MAX_RETRIES {
                    attempt += 1;
                    tokio::time::sleep(backoff_delay(attempt, retry_after)).await;
                    continue;
                }
                bail!(
                    "Azure Managed Identity token endpoint returned HTTP {status} after retries: \
                     {snippet}"
                );
            }
            if !status.is_success() {
                let snippet = read_bounded_text(response, MAX_ERROR_BYTES).await;
                bail!("Azure Managed Identity token endpoint returned HTTP {status}: {snippet}");
            }
            break response;
        };

        let bytes = read_bounded_bytes(response, MAX_TOKEN_RESPONSE_BYTES)
            .await
            .context("reading Azure Managed Identity token response body")?;
        let parsed: AzureTokenResponse = serde_json::from_slice(&bytes)
            .context("decoding Azure Managed Identity token response JSON")?;
        if parsed.access_token.trim().is_empty() {
            bail!("Azure Managed Identity token endpoint returned an empty access_token");
        }

        let ttl = token_ttl(parsed.expires_on.as_ref(), parsed.expires_in.as_ref());
        let refresh_after = ttl.saturating_sub(TOKEN_REFRESH_MARGIN);
        Ok(CachedToken {
            access_token: parsed.access_token,
            refresh_at: Instant::now() + refresh_after,
        })
    }

    fn resolve_token_endpoint(&self) -> (String, String, String, String) {
        if let Some(override_cfg) = &self.token_override {
            (
                override_cfg.url.clone(),
                override_cfg.header_name.clone(),
                override_cfg.header_value.clone(),
                override_cfg.api_version.clone(),
            )
        } else if let (Ok(endpoint), Ok(header)) = (
            std::env::var("IDENTITY_ENDPOINT"),
            std::env::var("IDENTITY_HEADER"),
        ) && !endpoint.trim().is_empty()
            && !header.trim().is_empty()
        {
            (
                endpoint,
                "X-IDENTITY-HEADER".to_owned(),
                header,
                "2019-08-01".to_owned(),
            )
        } else {
            (
                AZURE_IMDS_TOKEN_URL.to_owned(),
                "Metadata".to_owned(),
                "true".to_owned(),
                "2018-02-01".to_owned(),
            )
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

fn percent_encode_query(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    out
}

fn parse_u64_json(value: Option<&serde_json::Value>) -> Option<u64> {
    match value? {
        serde_json::Value::Number(num) => num.as_u64(),
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn token_ttl(
    expiry_epoch: Option<&serde_json::Value>,
    ttl_seconds: Option<&serde_json::Value>,
) -> Duration {
    if let Some(exp_epoch) = parse_u64_json(expiry_epoch)
        && let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH)
    {
        return Duration::from_secs(exp_epoch.saturating_sub(now.as_secs()));
    }
    if let Some(secs) = parse_u64_json(ttl_seconds) {
        return Duration::from_secs(secs);
    }
    DEFAULT_TOKEN_TTL
}

/// Transient HTTP statuses defined by Azure Managed Identity / IMDS retry
/// guidance (`404`, `408`, `410`, `429`, `5xx`).
fn is_transient_msi_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::NOT_FOUND
            | StatusCode::REQUEST_TIMEOUT
            | StatusCode::GONE
            | StatusCode::TOO_MANY_REQUESTS
            | StatusCode::INTERNAL_SERVER_ERROR
            | StatusCode::BAD_GATEWAY
            | StatusCode::SERVICE_UNAVAILABLE
            | StatusCode::GATEWAY_TIMEOUT
    )
}

fn resolve_embeddings_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim();
    let (base_raw, query) = match trimmed.split_once('?') {
        Some((base, q)) => (base.trim_end_matches('/'), Some(q)),
        None => (trimmed.trim_end_matches('/'), None),
    };
    let path = if base_raw.ends_with("/embeddings") || base_raw.contains("/openai/deployments/") {
        base_raw.to_owned()
    } else if base_raw.ends_with("/v1") {
        format!("{base_raw}/embeddings")
    } else {
        format!("{base_raw}/v1/embeddings")
    };
    match query {
        Some(q) if !q.is_empty() => format!("{path}?{q}"),
        _ => path,
    }
}

fn extract_url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if host_port.starts_with('[') {
        return None;
    }
    let host = host_port
        .split_once(':')
        .map_or(host_port, |(h, _)| h)
        .trim_end_matches('.');
    (!host.is_empty()).then_some(host)
}

fn is_azure_openai_url(url: &str) -> bool {
    let Some(host) = extract_url_host(url) else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower.ends_with(".openai.azure.com")
        || lower.ends_with(".cognitiveservices.azure.com")
        || lower.ends_with(".services.ai.azure.com")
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[test]
    fn order_by_index_reorders_shuffled_entries() {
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

        let ordered = EmbeddingsClient::order_by_index(data, 2).expect("reordering succeeds");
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
    fn resolve_embeddings_url_supports_openai_v1_azure_and_foundry() {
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

        let foundry_cog = "https://pgokf-dev-eus2-ai-01.cognitiveservices.azure.com/openai/deployments/text-embedding-3-large/embeddings?api-version=2024-06-01";
        assert_eq!(resolve_embeddings_url(foundry_cog), foundry_cog);
        assert!(is_azure_openai_url(foundry_cog));

        let foundry_v1 = "https://pgokf-dev-eus2-aif-01.services.ai.azure.com/openai/v1";
        assert_eq!(
            resolve_embeddings_url(foundry_v1),
            "https://pgokf-dev-eus2-aif-01.services.ai.azure.com/openai/v1/embeddings"
        );
        assert!(is_azure_openai_url(&resolve_embeddings_url(foundry_v1)));

        let foundry_v1_query =
            "https://pgokf-dev-eus2-aif-01.services.ai.azure.com/openai/v1?api-version=2024-06-01";
        assert_eq!(
            resolve_embeddings_url(foundry_v1_query),
            "https://pgokf-dev-eus2-aif-01.services.ai.azure.com/openai/v1/embeddings?api-version=2024-06-01"
        );

        assert!(!is_azure_openai_url(
            "https://evil.example/.openai.azure.com/v1/embeddings"
        ));
        assert!(!is_azure_openai_url("https://api.openai.com/v1/embeddings"));

        assert!(!looks_like_jwt("azure-api-key-hex"));
        assert!(looks_like_jwt("eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxIn0.sig"));
    }

    #[test]
    fn embed_auth_from_config_resolves_and_validates_modes() {
        assert_eq!(
            EmbedAuth::from_config(None, None, None).unwrap(),
            EmbedAuth::None
        );
        assert_eq!(
            EmbedAuth::from_config(Some("auto"), Some("secret".into()), None).unwrap(),
            EmbedAuth::ApiKey("secret".into())
        );
        assert_eq!(
            EmbedAuth::from_config(Some("auto"), None, Some("cid-123".into())).unwrap(),
            EmbedAuth::AzureManagedIdentity {
                client_id: Some("cid-123".into()),
                resource: AZURE_COGNITIVE_SERVICES_RESOURCE.into(),
            }
        );
        assert_eq!(
            EmbedAuth::from_config(Some("azure-managed-identity"), None, None).unwrap(),
            EmbedAuth::AzureManagedIdentity {
                client_id: None,
                resource: AZURE_COGNITIVE_SERVICES_RESOURCE.into(),
            }
        );
        assert!(EmbedAuth::from_config(None, Some("k".into()), Some("cid".into())).is_err());
        assert!(
            EmbedAuth::from_config(Some("azure-managed-identity"), Some("k".into()), None).is_err()
        );
        assert!(EmbedAuth::from_config(Some("api-key"), None, None).is_err());
        assert!(EmbedAuth::from_config(Some("bogus"), None, None).is_err());
    }

    fn parse_content_length(head: &str) -> usize {
        head.lines()
            .find_map(|line| {
                let (key, val) = line.split_once(':')?;
                key.eq_ignore_ascii_case("content-length")
                    .then(|| val.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0)
    }

    async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0_u8; 4096];
        loop {
            let n = stream.read(&mut tmp).await.expect("read request");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]);
                let content_len = parse_content_length(&head);
                if buf.len() >= pos + 4 + content_len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[tokio::test]
    async fn azure_managed_identity_caches_token_sends_dimensions_and_refreshes_on_401() {
        let token_hits = Arc::new(AtomicUsize::new(0));
        let token_hits_srv = Arc::clone(&token_hits);
        let token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_addr = token_listener.local_addr().unwrap();

        let token_task = tokio::spawn(async move {
            for i in 1..=2 {
                let (mut stream, _) = token_listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                assert!(req.contains("client_id=test-uami-id"), "req={req}");
                assert!(
                    req.contains("resource=https%3A%2F%2Fcognitiveservices.azure.com"),
                    "req={req}"
                );
                assert!(
                    req.to_ascii_lowercase()
                        .contains("x-identity-header: test-msi-secret"),
                    "req={req}"
                );
                token_hits_srv.fetch_add(1, Ordering::SeqCst);
                let body = format!(
                    r#"{{"access_token":"tok-{i}.payload.sig","expires_in":"3600","token_type":"Bearer"}}"#
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let embed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let embed_addr = embed_listener.local_addr().unwrap();
        let embed_task = tokio::spawn(async move {
            // Call 1: accepts tok-1
            {
                let (mut stream, _) = embed_listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                assert!(
                    req.contains("authorization: Bearer tok-1.payload.sig")
                        || req.contains("Authorization: Bearer tok-1.payload.sig"),
                    "req={req}"
                );
                assert!(req.contains(r#""dimensions":1536"#), "req={req}");
                let body = r#"{"data":[{"index":0,"embedding":[0.25,0.75]}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
            // Call 2a: rejects cached tok-1 with 401 -> forces refresh
            {
                let (mut stream, _) = embed_listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                assert!(req.contains("tok-1.payload.sig"), "req={req}");
                let body = r#"{"error":"expired"}"#;
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
            // Call 2b: accepts refreshed tok-2
            {
                let (mut stream, _) = embed_listener.accept().await.unwrap();
                let req = read_http_request(&mut stream).await;
                assert!(req.contains("tok-2.payload.sig"), "req={req}");
                let body = r#"{"data":[{"index":0,"embedding":[0.5,0.5]}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let mut client = EmbeddingsClient::with_auth(
            &format!("http://{embed_addr}/openai/deployments/text-embedding-3-large/embeddings?api-version=2024-06-01"),
            "text-embedding-3-large".to_owned(),
            EmbedAuth::AzureManagedIdentity {
                client_id: Some("test-uami-id".to_owned()),
                resource: AZURE_COGNITIVE_SERVICES_RESOURCE.to_owned(),
            },
        )
        .unwrap()
        .with_dimensions(Some(1536));
        client.token_override = Some(TokenEndpointOverride {
            url: format!("http://{token_addr}/msi/token"),
            header_name: "X-IDENTITY-HEADER".to_owned(),
            header_value: "test-msi-secret".to_owned(),
            api_version: "2019-08-01".to_owned(),
        });

        let first = client.embed(&["hello".to_owned()]).await.unwrap();
        assert_eq!(first, vec![vec![0.25, 0.75]]);
        assert_eq!(token_hits.load(Ordering::SeqCst), 1);

        let second = client.embed(&["world".to_owned()]).await.unwrap();
        assert_eq!(second, vec![vec![0.5, 0.5]]);
        assert_eq!(token_hits.load(Ordering::SeqCst), 2);

        token_task.await.unwrap();
        embed_task.await.unwrap();
    }

    #[tokio::test]
    async fn azure_mi_token_retries_transient_503_and_preserves_newer_cached_token() {
        let token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_addr = token_listener.local_addr().unwrap();
        let token_task = tokio::spawn(async move {
            // Attempt 1: transient 503 with Retry-After: 0
            {
                let (mut stream, _) = token_listener.accept().await.unwrap();
                let _ = read_http_request(&mut stream).await;
                let body = r#"{"error":"transient"}"#;
                let resp = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
            // Attempt 2: 200 OK
            {
                let (mut stream, _) = token_listener.accept().await.unwrap();
                let _ = read_http_request(&mut stream).await;
                let body = r#"{"access_token":"tok-fresh.payload.sig","expires_in":"3600"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let mut client = EmbeddingsClient::with_auth(
            "https://pgokf-dev-eus2-aif-01.cognitiveservices.azure.com/openai/deployments/text-embedding-3-large/embeddings?api-version=2024-06-01",
            "text-embedding-3-large".to_owned(),
            EmbedAuth::AzureManagedIdentity {
                client_id: None,
                resource: AZURE_COGNITIVE_SERVICES_RESOURCE.to_owned(),
            },
        )
        .unwrap();
        client.token_override = Some(TokenEndpointOverride {
            url: format!("http://{token_addr}/msi/token"),
            header_name: "X-IDENTITY-HEADER".to_owned(),
            header_value: "secret".to_owned(),
            api_version: "2019-08-01".to_owned(),
        });

        let token = client
            .azure_mi_token(None, AZURE_COGNITIVE_SERVICES_RESOURCE)
            .await
            .unwrap();
        assert_eq!(token, "tok-fresh.payload.sig");

        // Evicting a stale token that does not match must leave the fresh token intact.
        client.evict_stale_token("tok-older.payload.sig").await;
        assert_eq!(
            client
                .token_cache
                .read()
                .await
                .as_ref()
                .map(|c| c.access_token.as_str()),
            Some("tok-fresh.payload.sig")
        );

        // Evicting the matching token clears the cache.
        client.evict_stale_token("tok-fresh.payload.sig").await;
        assert!(client.token_cache.read().await.is_none());

        token_task.await.unwrap();
    }
}
