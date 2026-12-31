// SPDX-License-Identifier: AGPL-3.0-only
//! Search, filter-only browse, type-group expansion, and live facets.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::db::{ConceptSummary, Cursor, Facet, Hit, SearchQuery};
use crate::markdown;
use crate::service::CatalogService;
use crate::service::error::ServiceError;
use crate::type_groups::{self, GroupView};

/// Search execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchMode {
    #[default]
    Lexical,
    Hybrid,
    Semantic,
}

impl SearchMode {
    /// Parse `"lexical"`, `"hybrid"`, or `"semantic"`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "" | "lexical" => Some(Self::Lexical),
            "hybrid" => Some(Self::Hybrid),
            "semantic" => Some(Self::Semantic),
            _ => None,
        }
    }

    /// Canonical string identifier.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lexical => "lexical",
            Self::Hybrid => "hybrid",
            Self::Semantic => "semantic",
        }
    }
}

/// Unified hit item produced by lexical/hybrid/semantic search or filter-only browse.
#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub bundle_id: i64,
    pub bundle_name: String,
    pub concept_id: String,
    pub path: String,
    pub title: Option<String>,
    #[serde(rename = "type")]
    pub concept_type: Option<String>,
    pub rank: Option<f32>,
    pub headline_html: Option<String>,
    pub tags: Vec<String>,
}

/// Raw facet buckets returned for a query or catalog scope.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SearchFacets {
    pub types: Vec<Facet>,
    pub tags: Vec<Facet>,
    pub bundles: Vec<Facet>,
    pub statuses: Vec<Facet>,
    pub trust_tiers: Vec<Facet>,
}

/// Core result of running a search or filter-only browse (without facets).
#[derive(Debug, Clone, Serialize)]
pub struct SearchRun {
    pub mode: String,
    pub browsing: bool,
    pub degraded: bool,
    pub notice: Option<String>,
    pub hits: Vec<SearchHit>,
    pub next_cursor: Option<Cursor>,
}

/// Complete search + live facets + grouped types payload for `/api/v1/search`.
#[derive(Debug, Clone, Serialize)]
pub struct SearchReport {
    pub query: String,
    pub mode: String,
    pub browsing: bool,
    pub degraded: bool,
    pub notice: Option<String>,
    pub hits: Vec<SearchHit>,
    pub next_cursor: Option<Cursor>,
    pub facets: SearchFacets,
    pub type_groups: Vec<GroupView>,
    pub semantic_available: bool,
}

impl CatalogService {
    /// Expand `query.type_group` into exact `query.concept_types` using the
    /// catalog's complete visible type inventory.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn resolve_type_group(&self, query: &mut SearchQuery) -> Result<(), ServiceError> {
        let Some(slug) = query.type_group.clone() else {
            return Ok(());
        };
        let observed = self.db.catalog_types(query.bundle_id).await?;
        query.concept_types = type_groups::expand_group(&slug, &observed).unwrap_or_default();
        Ok(())
    }

    /// Execute search or filter-only browse, returning hits and optional next cursor.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn run_search_query(
        &self,
        mode: SearchMode,
        query: &SearchQuery,
        names: &BTreeMap<i64, String>,
    ) -> Result<SearchRun, ServiceError> {
        if query.query.is_empty() {
            if !query.has_filters() {
                return Ok(SearchRun {
                    mode: mode.as_str().to_owned(),
                    browsing: false,
                    degraded: false,
                    notice: None,
                    hits: Vec::new(),
                    next_cursor: None,
                });
            }
            return self.run_browse(query, names).await;
        }
        let mut notice = None;
        let mut degraded = false;
        let page = usize::try_from(query.limit).unwrap_or(usize::MAX);
        let mut hits = match (mode, self.embedder.as_ref()) {
            (SearchMode::Lexical, _) => self.db.search(query, query.limit + 1).await?,
            (requested, Some(embedder)) => {
                let embedding = match embedder.embed(std::slice::from_ref(&query.query)).await {
                    Ok(mut vectors) => vectors.pop(),
                    Err(error) => {
                        eprintln!("pgokf-service: embedding the query failed: {error:#}");
                        None
                    }
                };
                if let Some(embedding) = embedding {
                    self.db
                        .search_with_embedding(query, &embedding, requested == SearchMode::Hybrid)
                        .await?
                } else {
                    notice = Some(
                        "The embeddings service is unavailable; showing lexical results instead."
                            .to_owned(),
                    );
                    degraded = true;
                    self.db.search(query, query.limit + 1).await?
                }
            }
            (_, None) => {
                notice = Some(
                    "Semantic search is not configured on this server; showing lexical results."
                        .to_owned(),
                );
                degraded = true;
                self.db.search(query, query.limit + 1).await?
            }
        };
        let paginates = (mode == SearchMode::Lexical || degraded) && hits.len() > page;
        hits.truncate(page);
        let next_cursor = paginates
            .then(|| {
                hits.last().map(|h| Cursor {
                    rank: h.rank,
                    bundle_id: h.bundle_id,
                    concept_id: h.concept_id.clone(),
                })
            })
            .flatten();
        Ok(SearchRun {
            mode: mode.as_str().to_owned(),
            browsing: false,
            degraded,
            notice,
            hits: hits
                .into_iter()
                .map(|h| hit_to_search_hit(h, names))
                .collect(),
            next_cursor,
        })
    }

    async fn run_browse(
        &self,
        query: &SearchQuery,
        names: &BTreeMap<i64, String>,
    ) -> Result<SearchRun, ServiceError> {
        let page = usize::try_from(query.limit).unwrap_or(usize::MAX);
        let after = query
            .after
            .as_ref()
            .map(|c| (c.bundle_id, c.concept_id.as_str()));
        let mut rows = self
            .db
            .browse(query, after, i64::from(query.limit) + 1)
            .await?;
        let paginates = rows.len() > page;
        rows.truncate(page);
        let next_cursor = paginates
            .then(|| {
                rows.last().map(|c| Cursor {
                    rank: 0.0,
                    bundle_id: c.bundle_id,
                    concept_id: c.concept_id.clone(),
                })
            })
            .flatten();
        Ok(SearchRun {
            mode: "browse".to_owned(),
            browsing: true,
            degraded: false,
            notice: None,
            hits: rows
                .into_iter()
                .map(|c| summary_to_search_hit(c, names))
                .collect(),
            next_cursor,
        })
    }

    /// Load live facets for `query` (or catalog-wide facets when `query.query` is empty).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn load_facets(&self, query: &SearchQuery) -> Result<SearchFacets, ServiceError> {
        let (types, tags, bundles, statuses, trust_tiers) = if query.query.is_empty() {
            let b = query.bundle_id;
            (
                self.db.catalog_facets(b, "type").await?,
                self.db.catalog_facets(b, "tag").await?,
                Vec::new(),
                self.db.catalog_facets(b, "status").await?,
                self.db.catalog_facets(b, "trust_tier").await?,
            )
        } else {
            (
                self.db.facets(query, "type").await?,
                self.db.facets(query, "tag").await?,
                self.db.facets(query, "bundle").await?,
                self.db.facets(query, "status").await?,
                self.db.facets(query, "trust_tier").await?,
            )
        };
        Ok(SearchFacets {
            types,
            tags,
            bundles,
            statuses,
            trust_tiers,
        })
    }

    /// Full API search operation: resolves `type_group`, runs search/browse,
    /// loads live facets + `type_groups`, and reports semantic availability.
    /// When `allow_degraded` is `false` (API default), a fallback from semantic/hybrid
    /// to lexical returns [`ServiceError::BadGateway`].
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadGateway`] if semantic/hybrid search was requested
    /// without available embeddings and `allow_degraded` is `false`, or another
    /// [`ServiceError`] on catalog read failures.
    pub async fn search(
        &self,
        mode: SearchMode,
        mut query: SearchQuery,
        allow_degraded: bool,
    ) -> Result<SearchReport, ServiceError> {
        self.resolve_type_group(&mut query).await?;
        let names = self.bundle_names().await?;
        let run = self.run_search_query(mode, &query, &names).await?;
        if run.degraded && !allow_degraded {
            return Err(ServiceError::bad_gateway(run.notice.unwrap_or_else(|| {
                "The requested search mode is unavailable.".to_owned()
            })));
        }
        let facets = self.load_facets(&query).await?;
        let type_groups = type_groups::groups_from_facets(&facets.types);
        let index_status = self.db.index_status().await?;
        let semantic_available = is_semantic_available(self.embedder.is_some(), &index_status);
        Ok(SearchReport {
            query: query.query,
            mode: run.mode,
            browsing: run.browsing,
            degraded: run.degraded,
            notice: run.notice,
            hits: run.hits,
            next_cursor: run.next_cursor,
            facets,
            type_groups,
            semantic_available,
        })
    }
}

/// Determine whether semantic/hybrid search is usable given an embedder and
/// the nested JSON returned by `pgokf.index_status()` (`{ "bm25": {...},
/// "embedding": { "pgvector_available": bool, "embedded_rows": i64, ... } }`).
#[must_use]
pub fn is_semantic_available(has_embedder: bool, index_status: &serde_json::Value) -> bool {
    let embedding = &index_status["embedding"];
    let available = embedding["pgvector_available"].as_bool().unwrap_or(false);
    let rows = embedding["embedded_rows"].as_i64().unwrap_or(0);
    has_embedder && available && rows > 0
}

fn bundle_name(names: &BTreeMap<i64, String>, id: i64) -> String {
    names
        .get(&id)
        .cloned()
        .unwrap_or_else(|| format!("bundle {id}"))
}

fn hit_to_search_hit(hit: Hit, names: &BTreeMap<i64, String>) -> SearchHit {
    SearchHit {
        bundle_id: hit.bundle_id,
        bundle_name: bundle_name(names, hit.bundle_id),
        concept_id: hit.concept_id,
        path: hit.path,
        title: hit.title,
        concept_type: hit.concept_type,
        rank: Some(hit.rank),
        headline_html: hit.headline.as_deref().map(markdown::headline),
        tags: Vec::new(),
    }
}

fn summary_to_search_hit(c: ConceptSummary, names: &BTreeMap<i64, String>) -> SearchHit {
    SearchHit {
        bundle_id: c.bundle_id,
        bundle_name: bundle_name(names, c.bundle_id),
        concept_id: c.concept_id,
        path: c.path,
        title: c.title,
        concept_type: c.concept_type,
        rank: None,
        headline_html: c.description.as_deref().map(markdown::escape),
        tags: c.tags,
    }
}
