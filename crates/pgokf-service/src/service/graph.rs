// SPDX-License-Identifier: AGPL-3.0-only
//! Catalog-wide and concept-seeded graph assembly and type-group expansion.

use serde_json::Value;

use crate::db::{EdgeSource, Graph, GraphNode};
use crate::service::CatalogService;
use crate::service::catalog::concept_href;
use crate::service::error::ServiceError;
use crate::type_groups;
use crate::url::percent_encode;

/// How a graph visualization colors nodes: by hop distance from a seed, by
/// bundle, or by concept type within one bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorBy {
    Hops,
    Bundle,
    Type,
}

/// Request parameters for a catalog-wide or seeded graph query.
#[derive(Debug, Clone)]
pub struct CatalogGraphRequest {
    pub bundle_ids: Vec<i64>,
    pub types: Vec<String>,
    pub type_groups: Vec<String>,
    pub limit: i32,
    pub edges: EdgeSource,
    pub seed: Option<(i64, String)>,
    pub hops: i32,
}

/// Explore URL for a node carrying the picture's edge source.
#[must_use]
pub fn explore_href(bundle_id: i64, concept_id: &str, edges: EdgeSource) -> String {
    format!(
        "/api/graph?seed={}&edges={}",
        percent_encode(&format!("{bundle_id}:{concept_id}")),
        edges.as_str()
    )
}

/// Serialize a [`Graph`] into the canonical JSON payload shared by `/api/graph`
/// and `/api/v1/graph`.
#[must_use]
pub fn graph_json(
    seed: Option<(i64, &str)>,
    hops: i32,
    graph: &Graph,
    color_by: ColorBy,
    edges: EdgeSource,
) -> Value {
    let node_id = |bundle_id: i64, id: &str| format!("{bundle_id}:{id}");
    let group = |n: &GraphNode| match color_by {
        ColorBy::Hops => n.hops.to_string(),
        ColorBy::Bundle => n.bundle_name.clone(),
        ColorBy::Type => n
            .concept_type
            .clone()
            .unwrap_or_else(|| "untyped".to_owned()),
    };
    let mut legend: Vec<String> = Vec::new();
    let nodes: Vec<Value> = graph
        .nodes
        .iter()
        .map(|n| {
            let g = group(n);
            if color_by != ColorBy::Hops && !legend.contains(&g) {
                legend.push(g.clone());
            }
            serde_json::json!({
                "id": node_id(n.bundle_id, &n.id),
                "bundle_id": n.bundle_id,
                "bundle_name": n.bundle_name,
                "concept_id": n.id,
                "title": n.title.as_deref().unwrap_or(&n.id),
                "type": n.concept_type,
                "path": n.path,
                "hops": n.hops,
                "degree": n.degree,
                "group": g,
                "href": concept_href(n.bundle_id, &n.id),
                "graph_href": explore_href(n.bundle_id, &n.id, edges),
            })
        })
        .collect();
    let links: Vec<Value> = graph
        .links
        .iter()
        .map(|l| {
            serde_json::json!({
                "kind": "link",
                "source": node_id(l.bundle_id, &l.source),
                "target": node_id(l.bundle_id, &l.target),
                "count": l.count,
                "relations": l.relations,
                "texts": l.texts,
                "undirected": false,
            })
        })
        .chain(graph.relationships.iter().map(|r| {
            serde_json::json!({
                "kind": "relationship",
                "source": node_id(r.source_bundle_id, &r.source),
                "target": node_id(r.target_bundle_id, &r.target),
                "count": r.count,
                "relations": r.relations,
                "texts": Vec::<String>::new(),
                "undirected": r.undirected,
            })
        }))
        .collect();
    legend.sort();
    serde_json::json!({
        "seed": seed.map(|(b, id)| node_id(b, id)),
        "hops": hops,
        "color_by": match color_by {
            ColorBy::Hops => "hops",
            ColorBy::Bundle => "bundle",
            ColorBy::Type => "type",
        },
        "legend": legend,
        "total": graph.total,
        "shown": graph.nodes.len(),
        "nodes": nodes,
        "links": links,
    })
}

/// Expand exact `type` values and `type_group` slugs against the catalog's
/// observed type inventory. The boolean is `true` when filters were supplied
/// but expand to nothing (an impossible filter that must return an empty graph).
///
/// # Errors
///
/// Returns [`ServiceError::BadRequest`] when a `type_group` slug is unknown.
pub fn expand_graph_types(
    exact: &[String],
    groups: &[String],
    observed: &[String],
) -> Result<(Vec<String>, bool), ServiceError> {
    let mut types: Vec<String> = Vec::new();
    let mut filtered = false;
    for concept_type in exact {
        filtered = true;
        if !types.contains(concept_type) {
            types.push(concept_type.clone());
        }
    }
    for slug in groups {
        filtered = true;
        let expanded = type_groups::expand_group(slug, observed)
            .ok_or_else(|| ServiceError::bad_request("unknown type group"))?;
        for concept_type in expanded {
            if !types.contains(&concept_type) {
                types.push(concept_type);
            }
        }
    }
    let impossible = filtered && types.is_empty();
    Ok((types, impossible))
}

impl CatalogService {
    /// Resolve graph type filters against the catalog's full visible type inventory.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] for unknown type groups or a
    /// catalog error if reading visible types fails.
    pub async fn resolve_graph_types(
        &self,
        exact: &[String],
        groups: &[String],
    ) -> Result<(Vec<String>, bool), ServiceError> {
        let observed = if groups.is_empty() {
            Vec::new()
        } else {
            self.db.catalog_types(None).await?
        };
        expand_graph_types(exact, groups, &observed)
    }

    /// Build the neighborhood graph JSON seeded at `(bundle_id, concept_id)`.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if the seed concept is missing or
    /// hidden, or another [`ServiceError`] on database failures.
    pub async fn concept_graph(
        &self,
        bundle_id: i64,
        concept_id: &str,
        hops: i32,
        edges: EdgeSource,
    ) -> Result<Value, ServiceError> {
        let graph = self.db.graph(bundle_id, concept_id, hops, edges).await?;
        if graph.nodes.is_empty() {
            return Err(ServiceError::not_found("This concept"));
        }
        Ok(graph_json(
            Some((bundle_id, concept_id)),
            hops,
            &graph,
            ColorBy::Hops,
            edges,
        ))
    }

    /// Build the catalog-wide (or seeded) graph JSON.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] for unknown type groups,
    /// [`ServiceError::NotFound`] for a missing seed, or another [`ServiceError`].
    pub async fn catalog_graph(&self, req: &CatalogGraphRequest) -> Result<Value, ServiceError> {
        if let Some((seed_bundle, seed_id)) = &req.seed {
            return self
                .concept_graph(*seed_bundle, seed_id, req.hops, req.edges)
                .await;
        }
        let (types, impossible) = self
            .resolve_graph_types(&req.types, &req.type_groups)
            .await?;
        let graph = if impossible {
            Graph::default()
        } else {
            self.db
                .catalog_graph(&req.bundle_ids, &types, i64::from(req.limit), req.edges)
                .await?
        };
        let color_by = if req.bundle_ids.len() == 1 {
            ColorBy::Type
        } else {
            ColorBy::Bundle
        };
        Ok(graph_json(None, 0, &graph, color_by, req.edges))
    }
}
