// SPDX-License-Identifier: AGPL-3.0-only
//! Read & discovery operations: overview, status diagnostics, bundles,
//! bundle detail + logs + tree, full concept detail, and audited source/resource bytes.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use serde_json::Value;

use crate::db::{
    self, BundleInfo, BundleLogEntry, BundleStat, ConceptDetail, ConceptSummary, DuplicateGroup,
    ExactBytes, Failure, Hit, Link, Neighbor, PackageInfo, ResourceInfo, StaleConcept,
    SyncLogEntry, TreeEntry, Version,
};
use crate::identity::Principal;
use crate::links::Resolver;
use crate::markdown;
use crate::service::error::ServiceError;
use crate::service::workflow::ConceptWorkflowState;
use crate::service::{CatalogService, capped};
use crate::url::encode_path;

/// Overview payload returned by [`CatalogService::overview`].
#[derive(Debug, Clone, Serialize)]
pub struct OverviewReport {
    pub version: String,
    pub sql_version: String,
    pub health: Value,
    pub index_status: Value,
    pub stats: Vec<BundleStat>,
    pub sync_log: Vec<SyncLogEntry>,
}

/// Operations & diagnostics payload returned by [`CatalogService::status`].
#[derive(Debug, Clone, Serialize)]
pub struct StatusReport {
    pub version: String,
    pub sql_version: String,
    pub health: Value,
    pub index_status: Value,
    pub config: Value,
    pub stale: Vec<StaleConcept>,
    pub duplicates: Vec<DuplicateGroup>,
    pub sync_log: Vec<SyncLogEntry>,
}

/// Bundle detail payload returned by [`CatalogService::bundle_detail`].
#[derive(Debug, Clone, Serialize)]
pub struct BundleDetailReport {
    pub bundle: BundleInfo,
    pub concepts: Vec<ConceptSummary>,
    pub page_size: usize,
    pub shown: usize,
    pub has_more: bool,
    pub next_after: Option<String>,
    pub continued: bool,
    pub sync_log: Vec<SyncLogEntry>,
    pub activity_log: Vec<BundleLogEntry>,
}

/// Bundle tree payload returned by [`CatalogService::bundle_tree`].
#[derive(Debug, Clone, Serialize)]
pub struct BundleTreeReport {
    pub bundle_id: i64,
    pub truncated: bool,
    pub entries: Vec<TreeEntry>,
}

/// Outgoing and incoming concept links grouped for JSON consumers.
#[derive(Debug, Clone, Serialize)]
pub struct ConceptLinks {
    pub outgoing: Vec<Link>,
    pub incoming: Vec<Link>,
}

/// One similar concept with resolved bundle name and sanitized headline.
#[derive(Debug, Clone, Serialize)]
pub struct SimilarConcept {
    pub bundle_id: i64,
    pub bundle_name: String,
    pub concept_id: String,
    pub path: String,
    pub title: Option<String>,
    pub concept_type: Option<String>,
    pub rank: f32,
    pub headline_html: Option<String>,
}

/// Complete 8-tab concept detail payload returned by [`CatalogService::concept_detail`].
#[derive(Debug, Clone, Serialize)]
pub struct ConceptDetailReport {
    pub concept: ConceptDetail,
    pub body_html: String,
    pub links: ConceptLinks,
    pub package: Option<PackageInfo>,
    pub resource: Option<ResourceInfo>,
    pub neighbors: Vec<Neighbor>,
    pub hops: i32,
    pub similar: Vec<SimilarConcept>,
    pub history: Vec<Version>,
    pub workflow: ConceptWorkflowState,
}

impl CatalogService {
    /// Load overview telemetry (health, versions, index status, bundle stats, recent sync log).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn overview(&self) -> Result<OverviewReport, ServiceError> {
        let (version, sql_version) = self.db.versions().await?;
        let health = self.db.health().await?;
        let index_status = self.db.index_status().await?;
        let stats = self.db.catalog_stats().await?;
        let sync_log = self.db.sync_log(None, 10).await?;
        Ok(OverviewReport {
            version,
            sql_version,
            health,
            index_status,
            stats,
            sync_log,
        })
    }

    /// Load detailed catalog diagnostics (health, indexes, config policy, stale concepts,
    /// duplicate groups, and sync log).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn status(&self) -> Result<StatusReport, ServiceError> {
        let (version, sql_version) = self.db.versions().await?;
        let health = self.db.health().await?;
        let index_status = self.db.index_status().await?;
        let config = self.db.config().await?;
        let stale = self.db.stale().await?;
        let duplicates = self.db.duplicates().await?;
        let sync_log = self.db.sync_log(None, 50).await?;
        Ok(StatusReport {
            version,
            sql_version,
            health,
            index_status,
            config,
            stale,
            duplicates,
            sync_log,
        })
    }

    /// List visible bundles with catalog statistics.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn bundles(&self) -> Result<Vec<BundleStat>, ServiceError> {
        Ok(self.db.catalog_stats().await?)
    }

    /// Map visible bundle ids to display names.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn bundle_names(&self) -> Result<BTreeMap<i64, String>, ServiceError> {
        Ok(self
            .db
            .bundles()
            .await?
            .into_iter()
            .map(|b| (b.id, b.name))
            .collect())
    }

    /// Load one bundle's metadata, paginated concepts, sync history, and `log.md` activity log.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if the bundle is missing or hidden,
    /// or another [`ServiceError`] on catalog failures.
    pub async fn bundle_detail(
        &self,
        id: i64,
        after: Option<&str>,
        page_size: usize,
    ) -> Result<BundleDetailReport, ServiceError> {
        let bundle = self
            .db
            .bundle(id)
            .await?
            .ok_or_else(|| ServiceError::not_found("This bundle"))?;
        let limit = i64::try_from(page_size).unwrap_or(i64::MAX);
        let mut concepts = self.db.bundle_concepts(id, after, limit + 1).await?;
        let has_more = concepts.len() > page_size;
        concepts.truncate(page_size);
        let next_after = has_more
            .then(|| concepts.last().map(|c| c.path.clone()))
            .flatten();
        let shown = concepts.len();
        let sync_log = self.db.sync_log(Some(id), 20).await?;
        let activity_log = self.db.bundle_log(id, 50).await?;
        Ok(BundleDetailReport {
            bundle,
            concepts,
            page_size,
            shown,
            has_more,
            next_after,
            continued: after.is_some(),
            sync_log,
            activity_log,
        })
    }

    /// List one bundle's file picker tree capped at `cap` rows.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] on catalog read failures.
    pub async fn bundle_tree(&self, id: i64, cap: i64) -> Result<BundleTreeReport, ServiceError> {
        let (entries, truncated) = capped(self.db.bundle_tree(id, cap + 1).await?, cap);
        Ok(BundleTreeReport {
            bundle_id: id,
            truncated,
            entries,
        })
    }

    /// Load the complete 8-tab concept detail payload including rendered
    /// sanitized HTML body, links, package/resource metadata, neighbors,
    /// similar concepts, version history, and workflow eligibility.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] if the concept does not exist or is
    /// hidden from this session, or another [`ServiceError`] on database failures.
    pub async fn concept_detail(
        &self,
        bundle_id: i64,
        concept_id: &str,
        hops: i32,
        principal: Option<&Principal>,
    ) -> Result<ConceptDetailReport, ServiceError> {
        let concept = self
            .db
            .concept(bundle_id, concept_id)
            .await?
            .ok_or_else(|| ServiceError::not_found("This concept"))?;
        let (outgoing, incoming) = self.db.links(bundle_id, concept_id).await?;
        let package = match concept.concept_type.as_deref() {
            Some("Skill") => self.db.package(bundle_id, concept_id).await?,
            _ => None,
        };
        let resource = match concept.concept_type.as_deref() {
            Some("Script" | "Reference") => self.db.resource(bundle_id, concept_id).await?,
            _ => None,
        };
        let body_html = self
            .render_concept_html(&concept, &outgoing, resource.as_ref())
            .await?;
        let neighbors = self.db.neighbors(bundle_id, concept_id, hops).await?;
        let history = self.db.history(bundle_id, concept_id, 50).await?;
        let names = self.bundle_names().await?;
        let similar = self
            .db
            .similar(bundle_id, concept_id, 8)
            .await?
            .into_iter()
            .map(|hit| similar_from_hit(hit, &names))
            .collect();
        let workflow = self.concept_workflow_state(principal, &concept).await?;
        Ok(ConceptDetailReport {
            concept,
            body_html,
            links: ConceptLinks { outgoing, incoming },
            package,
            resource,
            neighbors,
            hops,
            similar,
            history,
            workflow,
        })
    }

    /// Render a concept's HTML body according to its resource type and link resolution.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError`] if loading exact Markdown reference bytes fails.
    pub async fn render_concept_html(
        &self,
        concept: &ConceptDetail,
        outgoing: &[Link],
        resource: Option<&ResourceInfo>,
    ) -> Result<String, ServiceError> {
        match resource {
            Some(r) if r.textual && !r.is_markdown() => Ok(verbatim_body(&concept.body_text)),
            Some(r) if !r.textual => Ok(String::new()),
            Some(_) => {
                let exact = self
                    .db
                    .exact_bytes(concept.bundle_id, &concept.concept_id)
                    .await?
                    .and_then(|exact| String::from_utf8(exact.bytes).ok());
                Ok(render_concept_source(concept, outgoing, exact.as_deref()))
            }
            None => Ok(render_concept_body(concept, outgoing)),
        }
    }

    /// Retrieve raw stored Markdown source bytes via the audited reader.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] when missing, hidden, or stored without source.
    pub async fn concept_source(
        &self,
        bundle_id: i64,
        concept_id: &str,
    ) -> Result<Vec<u8>, ServiceError> {
        match self.db.source_bytes(bundle_id, concept_id).await {
            Ok(bytes) => Ok(bytes),
            Err(error) if db::classify(&error) == Failure::InvalidInput => {
                Err(ServiceError::not_found("The stored source of this concept"))
            }
            Err(error) => Err(ServiceError::from(error)),
        }
    }

    /// Retrieve exact package/resource bytes via the audited reader.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::NotFound`] when missing or hidden.
    pub async fn concept_resource(
        &self,
        bundle_id: i64,
        concept_id: &str,
    ) -> Result<ExactBytes, ServiceError> {
        match self.db.exact_bytes(bundle_id, concept_id).await {
            Ok(Some(found)) => Ok(found),
            Ok(None) => Err(ServiceError::not_found("The stored bytes of this concept")),
            Err(error) if db::classify(&error) == Failure::InvalidInput => {
                Err(ServiceError::not_found("The stored bytes of this concept"))
            }
            Err(error) => Err(ServiceError::from(error)),
        }
    }
}

fn similar_from_hit(hit: Hit, names: &BTreeMap<i64, String>) -> SimilarConcept {
    let bundle_name = names
        .get(&hit.bundle_id)
        .cloned()
        .unwrap_or_else(|| format!("bundle {}", hit.bundle_id));
    SimilarConcept {
        bundle_id: hit.bundle_id,
        bundle_name,
        concept_id: hit.concept_id,
        path: hit.path,
        title: hit.title,
        concept_type: hit.concept_type,
        rank: hit.rank,
        headline_html: hit.headline.as_deref().map(markdown::headline),
    }
}

/// Format a concept's canonical web path `/concepts/<bundle_id>/<encoded_id>`.
#[must_use]
pub fn concept_href(bundle_id: i64, concept_id: &str) -> String {
    format!("/concepts/{bundle_id}/{}", encode_path(concept_id))
}

/// Render a script or plain-text reference verbatim in a fenced code block.
#[must_use]
pub fn verbatim_body(text: &str) -> String {
    let longest_run = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest_run.max(2) + 1);
    markdown::render(&format!("{fence}\n{text}\n{fence}\n"))
}

/// Render a concept's stored Markdown body (or search text fallback) to sanitized HTML.
#[must_use]
pub fn render_concept_body(concept: &ConceptDetail, outgoing: &[Link]) -> String {
    let source = concept
        .source
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok());
    render_concept_source(concept, outgoing, source)
}

/// Render `source` Markdown with the catalog's resolved outgoing links, or
/// fall back to `concept.body_text` when `source` is absent.
#[must_use]
pub fn render_concept_source(
    concept: &ConceptDetail,
    outgoing: &[Link],
    source: Option<&str>,
) -> String {
    let title = concept.title.as_deref().unwrap_or(&concept.concept_id);
    let Some(source) = source else {
        return markdown::render(&concept.body_text);
    };
    let targets: HashMap<&str, String> = outgoing
        .iter()
        .filter(|l| l.resolved)
        .filter_map(|l| {
            Some((
                l.target_path.as_deref()?,
                concept_href(l.bundle_id, l.target_id.as_deref()?),
            ))
        })
        .collect();
    let resolver = Resolver::new(&concept.path, targets);
    let body = markdown::strip_leading_title(markdown::strip_frontmatter(source), title);
    markdown::render_with_links(body, &|href| resolver.resolve(href))
}
