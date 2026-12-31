// SPDX-License-Identifier: AGPL-3.0-only
//! Read & discovery `/api/v1/*` handlers: overview, search/browse/facets,
//! bundles, bundle detail & tree, concept detail/source/resource, graph, and status.

use axum::Json;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderValue, header};
use axum::response::IntoResponse;
use pgokf_service::db::{Cursor, EdgeSource, SearchQuery};
use pgokf_service::service::graph::CatalogGraphRequest;
use pgokf_service::service::search::SearchMode;
use pgokf_service::service::{
    BUNDLE_PAGE, GRAPH_DEFAULT_NODES, GRAPH_MAX_NODES, TREE_CAP, non_empty, parse_hops,
};
use pgokf_service::type_groups;
use pgokf_service::url::percent_decode;
use serde::Deserialize;

use crate::api_v1::{ApiError, ApiResult, Shared, require_api_viewer};
use crate::auth::Session;
use crate::routes::{content_disposition, resource_disposition, safe_media_type};

const DEFAULT_SEARCH_LIMIT: i32 = 20;
const MAX_SEARCH_LIMIT: i32 = 100;

pub(super) async fn overview(State(app): State<Shared>, session: Session) -> ApiResult {
    require_api_viewer(&session)?;
    let report = app.service.overview().await?;
    Ok(Json(report).into_response())
}

pub(super) async fn status(State(app): State<Shared>, session: Session) -> ApiResult {
    require_api_viewer(&session)?;
    let report = app.service.status().await?;
    Ok(Json(report).into_response())
}

pub(super) async fn bundles(State(app): State<Shared>, session: Session) -> ApiResult {
    require_api_viewer(&session)?;
    let stats = app.service.bundles().await?;
    Ok(Json(stats).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct BundleDetailQuery {
    #[serde(default)]
    after: String,
    limit: Option<usize>,
}

pub(super) async fn bundle_detail(
    State(app): State<Shared>,
    session: Session,
    Path(id): Path<i64>,
    Query(params): Query<BundleDetailQuery>,
) -> ApiResult {
    require_api_viewer(&session)?;
    let page_size = match params.limit {
        None => BUNDLE_PAGE,
        Some(n) if (1..=BUNDLE_PAGE).contains(&n) => n,
        Some(_) => {
            return Err(ApiError::bad_request(format!(
                "limit must be between 1 and {BUNDLE_PAGE}"
            )));
        }
    };
    let after = non_empty(&params.after);
    let report = app
        .service
        .bundle_detail(id, after.as_deref(), page_size)
        .await?;
    Ok(Json(report).into_response())
}

pub(super) async fn bundle_tree(
    State(app): State<Shared>,
    session: Session,
    Path(id): Path<i64>,
) -> ApiResult {
    require_api_viewer(&session)?;
    let report = app.service.bundle_tree(id, TREE_CAP).await?;
    Ok(Json(report).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct SearchV1Query {
    #[serde(default)]
    q: String,
    #[serde(default)]
    bundle: String,
    #[serde(default, rename = "type")]
    concept_type: String,
    #[serde(default)]
    type_group: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    trust: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    limit: String,
    #[serde(default)]
    after_rank: String,
    #[serde(default)]
    after_bundle: String,
    #[serde(default)]
    after_id: String,
    #[serde(default)]
    allow_fallback: bool,
}

impl SearchV1Query {
    fn into_request(self) -> Result<(SearchMode, SearchQuery), ApiError> {
        let mode = SearchMode::parse(&self.mode)
            .ok_or_else(|| ApiError::bad_request("mode must be lexical, hybrid, or semantic"))?;
        let bundle_id = match non_empty(&self.bundle) {
            None => None,
            Some(raw) => Some(
                raw.parse::<i64>()
                    .map_err(|_| ApiError::bad_request("bundle must be an integer id"))?,
            ),
        };
        let limit = match non_empty(&self.limit) {
            None => DEFAULT_SEARCH_LIMIT,
            Some(raw) => raw
                .parse::<i32>()
                .ok()
                .filter(|n| (1..=MAX_SEARCH_LIMIT).contains(n))
                .ok_or_else(|| {
                    ApiError::bad_request(format!("limit must be between 1 and {MAX_SEARCH_LIMIT}"))
                })?,
        };
        let type_group = non_empty(&self.type_group);
        if let Some(slug) = &type_group
            && !type_groups::is_known_slug(slug)
        {
            return Err(ApiError::bad_request("unknown type group"));
        }
        let concept_type = non_empty(&self.concept_type);
        if type_group.is_some() && concept_type.is_some() {
            return Err(ApiError::bad_request(
                "type and type_group are mutually exclusive",
            ));
        }
        let concept_types = concept_type.into_iter().collect();
        let tags: Vec<String> = self
            .tags
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect();
        let after = parse_cursor(&self.after_rank, &self.after_bundle, &self.after_id)?;
        Ok((
            mode,
            SearchQuery {
                query: self.q.trim().to_owned(),
                bundle_id,
                concept_types,
                type_group,
                tags,
                status: non_empty(&self.status),
                trust_tier: non_empty(&self.trust),
                limit,
                after,
            },
        ))
    }
}

fn parse_cursor(rank: &str, bundle: &str, id: &str) -> Result<Option<Cursor>, ApiError> {
    let (r, b, i) = (non_empty(rank), non_empty(bundle), non_empty(id));
    match (r, b, i) {
        (None, None, None) => Ok(None),
        (Some(r), Some(b), Some(i)) => {
            let rank = r
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(|| ApiError::bad_request("cursor rank must be a finite number"))?;
            let bundle_id = b
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("cursor bundle must be an integer id"))?;
            Ok(Some(Cursor {
                rank,
                bundle_id,
                concept_id: i,
            }))
        }
        _ => Err(ApiError::bad_request(
            "after_rank, after_bundle, and after_id must be given together",
        )),
    }
}

pub(super) async fn search(
    State(app): State<Shared>,
    session: Session,
    Query(params): Query<SearchV1Query>,
) -> ApiResult {
    require_api_viewer(&session)?;
    let allow_fallback = params.allow_fallback;
    let (mode, query) = params.into_request()?;
    let report = app.service.search(mode, query, allow_fallback).await?;
    Ok(Json(report).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ConceptV1Query {
    #[serde(default)]
    hops: String,
}

pub(super) async fn concept_detail(
    State(app): State<Shared>,
    session: Session,
    Path((bundle_id, concept_id)): Path<(i64, String)>,
    Query(params): Query<ConceptV1Query>,
) -> ApiResult {
    let principal = require_api_viewer(&session)?;
    let hops = parse_hops(&params.hops);
    let report = app
        .service
        .concept_detail(bundle_id, &concept_id, hops, principal.as_ref())
        .await?;
    Ok(Json(report).into_response())
}

pub(super) async fn concept_source(
    State(app): State<Shared>,
    session: Session,
    Path((bundle_id, concept_id)): Path<(i64, String)>,
) -> ApiResult {
    require_api_viewer(&session)?;
    let bytes = app.service.concept_source(bundle_id, &concept_id).await?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/markdown; charset=utf-8"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&content_disposition(&concept_id))
                    .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
            ),
        ],
        bytes,
    )
        .into_response())
}

pub(super) async fn concept_resource(
    State(app): State<Shared>,
    session: Session,
    Path((bundle_id, concept_id)): Path<(i64, String)>,
) -> ApiResult {
    require_api_viewer(&session)?;
    let found = app.service.concept_resource(bundle_id, &concept_id).await?;
    let content_type = safe_media_type(&found.media_type);
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_str(&content_type)
                    .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&resource_disposition(&concept_id, found.is_manifest))
                    .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
            ),
        ],
        found.bytes,
    )
        .into_response())
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ConceptGraphQuery {
    #[serde(default)]
    hops: String,
    #[serde(default)]
    edges: String,
}

fn parse_edge_source(raw: &str) -> Result<EdgeSource, ApiError> {
    match non_empty(raw).as_deref() {
        None | Some("both") => Ok(EdgeSource::Both),
        Some("links") => Ok(EdgeSource::Links),
        Some("rels") => Ok(EdgeSource::Relationships),
        Some(_) => Err(ApiError::bad_request("edges must be links, rels, or both")),
    }
}

pub(super) async fn concept_graph(
    State(app): State<Shared>,
    session: Session,
    Path((bundle_id, concept_id)): Path<(i64, String)>,
    Query(params): Query<ConceptGraphQuery>,
) -> ApiResult {
    require_api_viewer(&session)?;
    let hops = parse_hops(&params.hops);
    let edges = parse_edge_source(&params.edges)?;
    let payload = app
        .service
        .concept_graph(bundle_id, &concept_id, hops, edges)
        .await?;
    Ok(Json(payload).into_response())
}

pub(super) async fn catalog_graph(
    State(app): State<Shared>,
    session: Session,
    RawQuery(query): RawQuery,
) -> ApiResult {
    require_api_viewer(&session)?;
    let req = parse_catalog_graph_query(query.as_deref())?;
    let payload = app.service.catalog_graph(&req).await?;
    Ok(Json(payload).into_response())
}

fn parse_catalog_graph_query(query: Option<&str>) -> Result<CatalogGraphRequest, ApiError> {
    let mut bundle_ids = Vec::new();
    let mut types = Vec::new();
    let mut type_groups = Vec::new();
    let mut limit_raw = String::new();
    let mut edges_raw = String::new();
    let mut seed_raw = String::new();
    let mut hops_raw = String::new();
    if let Some(q) = query {
        for pair in q.split('&') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            let val = percent_decode(v);
            match percent_decode(k).as_str() {
                "bundle" => {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        let id = trimmed
                            .parse::<i64>()
                            .map_err(|_| ApiError::bad_request("bundle must be an integer id"))?;
                        if !bundle_ids.contains(&id) {
                            bundle_ids.push(id);
                        }
                    }
                }
                "type" => push_unique(&mut types, &val),
                "type_group" => push_unique(&mut type_groups, &val),
                "limit" => limit_raw = val,
                "edges" => edges_raw = val,
                "seed" => seed_raw = val,
                "hops" => hops_raw = val,
                _ => {}
            }
        }
    }
    let edges = parse_edge_source(&edges_raw)?;
    let seed = match non_empty(&seed_raw) {
        None => None,
        Some(raw) => match raw.split_once(':') {
            Some((b, id)) if !id.is_empty() => Some((
                b.parse::<i64>()
                    .map_err(|_| ApiError::bad_request("seed must be bundle_id:concept_id"))?,
                id.to_owned(),
            )),
            _ => return Err(ApiError::bad_request("seed must be bundle_id:concept_id")),
        },
    };
    let limit = limit_raw
        .parse::<i32>()
        .ok()
        .filter(|n| (1..=GRAPH_MAX_NODES).contains(n))
        .unwrap_or(GRAPH_DEFAULT_NODES);
    let hops = parse_hops(&hops_raw);
    Ok(CatalogGraphRequest {
        bundle_ids,
        types,
        type_groups,
        limit,
        edges,
        seed,
        hops,
    })
}

fn push_unique(list: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if !trimmed.is_empty() && !list.iter().any(|existing| existing == trimmed) {
        list.push(trimmed.to_owned());
    }
}
