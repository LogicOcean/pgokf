// SPDX-License-Identifier: AGPL-3.0-only
//! Headless PGOKF catalog application service ([`CatalogService`]).
//!
//! Encapsulates all 12 non-HTML PGOKF catalog workflows so both the standalone
//! Askama web UI (`pgokf-web`) and the versioned `/api/v1/*` JSON REST API
//! execute identical validation, lock ordering, and 4-eyes review rules.

pub mod admin;
pub mod catalog;
pub mod error;
pub mod graph;
pub mod plugins;
pub mod search;
pub mod workflow;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use pgokf_companion::embeddings::EmbeddingsClient;

use crate::db::Db;
#[cfg(any(test, feature = "test-support"))]
use crate::db::RegistryRepository;
use crate::mcp_tokens::McpTokens;
use crate::producer::ProducerAdmin;
use crate::store::Stores;

pub use error::{ServiceError, is_sql_state, workspace_error};

/// Maximum concurrent plugin builds allowed at once so builds cannot starve
/// the reader pool.
pub const MAX_PLUGIN_BUILDS: usize = 2;
/// Maximum concepts returned by one bundle tree request.
pub const TREE_CAP: i64 = 5000;
/// Default page size for concepts inside one bundle.
pub const BUNDLE_PAGE: usize = 500;
/// Maximum items returned by the review queue.
pub const REVIEW_LIMIT: i64 = 500;
/// Maximum bytes accepted by one upload request (32 MiB).
pub const UPLOAD_LIMIT: usize = 32 * 1024 * 1024;
/// Maximum Markdown documents accepted in one upload request.
pub const MAX_UPLOAD_FILES: usize = 200;
/// Default hop count for neighborhood queries.
pub const DEFAULT_HOPS: i32 = 2;
/// Maximum hop count for neighborhood queries.
pub const MAX_HOPS: i32 = 4;
/// Default node limit for catalog-wide graph queries.
pub const GRAPH_DEFAULT_NODES: i32 = 300;
/// Maximum node limit for catalog-wide graph queries.
pub const GRAPH_MAX_NODES: i32 = 2000;

/// Headless application service owning pooled connections, concurrency locks,
/// optional writer/embedder/producer clients, and catalog metadata.
pub struct CatalogService {
    /// Pooled reader connection (`pgokf_reader`).
    pub db: Db,
    /// Optional pooled writer connection (`pgokf_writer`); `None` keeps writes off.
    pub writer: Option<Db>,
    /// Optional MCP bearer token store; `None` when no writer pool is configured.
    pub mcp_tokens: Option<McpTokens>,
    /// Serializes bundle rebuilds within this process. Always acquired BEFORE
    /// any `PostgreSQL` advisory lock (`writer.lock_content_bundle`).
    pub rebuilds: tokio::sync::Mutex<()>,
    /// Bounds concurrent plugin preview/build runs to [`MAX_PLUGIN_BUILDS`].
    pub builds: tokio::sync::Semaphore,
    /// Optional local directory bundle mapping (`--bundles-dir`).
    pub stores: Stores,
    /// Optional embeddings client for semantic/hybrid search.
    pub embedder: Option<EmbeddingsClient>,
    /// Optional on-demand trigger for update-driven embedding sync.
    pub embed_sync_trigger: Option<Arc<tokio::sync::Notify>>,
    /// Optional repository-registry producer admin API client.
    pub producer: Option<ProducerAdmin>,
    /// Display name of this catalog.
    pub catalog_name: String,
    /// Optional multi-tenant scope (`OKF_TENANT`).
    pub tenant: Option<String>,
    /// Catalog extension version observed at startup.
    pub version: String,
    /// Test seam pinning `Db::registry_repository_visible`.
    #[cfg(any(test, feature = "test-support"))]
    pub registry_visible: Option<bool>,
    /// Test seam pinning `Db::registry_repositories`.
    #[cfg(any(test, feature = "test-support"))]
    pub registry_rows: Option<Vec<RegistryRepository>>,
}

/// Configuration bundle for constructing a [`CatalogService`].
pub struct CatalogServiceConfig {
    pub db: Db,
    pub writer: Option<Db>,
    pub mcp_tokens: Option<McpTokens>,
    pub stores: Stores,
    pub embedder: Option<EmbeddingsClient>,
    pub embed_sync_trigger: Option<Arc<tokio::sync::Notify>>,
    pub producer: Option<ProducerAdmin>,
    pub catalog_name: String,
    pub tenant: Option<String>,
    pub version: String,
}

impl CatalogService {
    /// Construct a [`CatalogService`] with bounded rebuild mutex and plugin build semaphore.
    #[must_use]
    pub fn new(cfg: CatalogServiceConfig) -> Self {
        Self {
            db: cfg.db,
            writer: cfg.writer,
            mcp_tokens: cfg.mcp_tokens,
            rebuilds: tokio::sync::Mutex::new(()),
            builds: tokio::sync::Semaphore::new(MAX_PLUGIN_BUILDS),
            stores: cfg.stores,
            embedder: cfg.embedder,
            embed_sync_trigger: cfg.embed_sync_trigger,
            producer: cfg.producer,
            catalog_name: cfg.catalog_name,
            tenant: cfg.tenant,
            version: cfg.version,
            #[cfg(any(test, feature = "test-support"))]
            registry_visible: None,
            #[cfg(any(test, feature = "test-support"))]
            registry_rows: None,
        }
    }

    /// Return the configured writer pool, or `503 Service Unavailable`.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] when no writer connection is configured.
    pub fn writer(&self) -> Result<&Db, ServiceError> {
        self.writer.as_ref().ok_or_else(|| {
            ServiceError::unavailable(
                "The human workflow is off: this server has no writer connection (OKF_PG_WRITER_URL).",
            )
        })
    }

    /// Return the configured MCP token store, or `503 Service Unavailable`.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] when MCP tokens are unavailable.
    pub fn mcp_tokens_store(&self) -> Result<&McpTokens, ServiceError> {
        self.mcp_tokens.as_ref().ok_or_else(|| {
            ServiceError::unavailable("MCP tokens need the writer connection (OKF_PG_WRITER_URL).")
        })
    }

    /// Return the configured producer admin client, or `503 Service Unavailable`.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] when no producer admin API is configured.
    pub fn producer_admin(&self) -> Result<&ProducerAdmin, ServiceError> {
        self.producer.as_ref().ok_or_else(|| {
            ServiceError::unavailable(
                "Credential management needs the producer admin API; this server has neither \
                 OKF_PRODUCER_ADMIN_URL nor OKF_PRODUCER_ADMIN_TOKEN.",
            )
        })
    }
}

/// Keep at most `cap` rows of a listing fetched with one extra row, reporting
/// whether the listing was truncated.
#[must_use]
pub fn capped<T>(mut rows: Vec<T>, cap: i64) -> (Vec<T>, bool) {
    let cap = usize::try_from(cap).unwrap_or(usize::MAX);
    let truncated = rows.len() > cap;
    rows.truncate(cap);
    (rows, truncated)
}

/// Trim a string and turn an empty one into `None`.
#[must_use]
pub fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Parse a hop count bounded to `1..=MAX_HOPS`, defaulting to [`DEFAULT_HOPS`].
#[must_use]
pub fn parse_hops(raw: &str) -> i32 {
    raw.parse::<i32>()
        .ok()
        .filter(|h| (1..=MAX_HOPS).contains(h))
        .unwrap_or(DEFAULT_HOPS)
}
