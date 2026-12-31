// SPDX-License-Identifier: AGPL-3.0-only
//! Plugin `/api/v1/plugins/*` handlers: targets catalog, preview, `.zip` build,
//! and `okf-workspace.lock` freshness check.

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::IntoResponse;
use pgokf_service::service::non_empty;
use pgokf_service::service::plugins::list_plugin_targets;
use pgokf_workspace::{
    BuildOptions, Component, ConceptRef, CustomHarness, Direction, Selection, Shape, StalePolicy,
    Target,
};
use serde::Deserialize;
use serde_json::Value;

use crate::api_v1::{ApiError, ApiResult, Shared, require_api_viewer};
use crate::auth::Session;

const DEFAULT_PLUGIN_NAME: &str = "catalog-knowledge";

pub(super) async fn list_targets(session: Session) -> ApiResult {
    require_api_viewer(&session)?;
    Ok(Json(list_plugin_targets()).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct PluginBuildBody {
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    skills_dir: Option<String>,
    #[serde(default)]
    harness: Option<CustomHarness>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    base_model: Option<String>,
    #[serde(default)]
    all: bool,
    #[serde(default)]
    bundle_id: Option<i64>,
    #[serde(default)]
    bundle_ids: Vec<i64>,
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    concept_ids: Vec<String>,
    #[serde(default)]
    picks: Vec<String>,
    #[serde(default)]
    seeds: Vec<String>,
    #[serde(default)]
    relation_types: Vec<String>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    hops: Option<usize>,
    #[serde(default)]
    require_closure: bool,
    #[serde(default)]
    stale_policy: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    verified_only: bool,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    components: Vec<String>,
    #[serde(default)]
    mcp_command: Option<String>,
    #[serde(default)]
    mcp_url: Option<String>,
    #[serde(default)]
    web_url: Option<String>,
}

fn parse_plugin_request(
    app: &Shared,
    body: PluginBuildBody,
) -> Result<(BuildOptions, Selection), ApiError> {
    let (target, harness) = resolve_target_and_harness(
        body.target.as_deref(),
        body.kind.as_deref(),
        body.agent.as_deref(),
        body.skills_dir.as_deref(),
        body.harness,
    )?;

    if let Some(limit) = body.limit
        && !(1..=pgokf_workspace::MAX_CONCEPTS).contains(&limit)
    {
        return Err(ApiError::bad_request(format!(
            "limit must be between 1 and {}",
            pgokf_workspace::MAX_CONCEPTS
        )));
    }
    if let Some(hops) = body.hops
        && !(1..=pgokf_workspace::MAX_HOPS).contains(&hops)
    {
        return Err(ApiError::bad_request(format!(
            "hops must be between 1 and {}",
            pgokf_workspace::MAX_HOPS
        )));
    }
    let stale_policy = match body.stale_policy.as_deref().and_then(non_empty) {
        None => StalePolicy::Warn,
        Some(id) => StalePolicy::parse(&id)
            .ok_or_else(|| ApiError::bad_request("stale_policy must be warn or exclude"))?,
    };
    let direction = match body.direction.as_deref().and_then(non_empty) {
        None => Direction::Outbound,
        Some(id) => Direction::parse(&id)
            .ok_or_else(|| ApiError::bad_request("direction must be outbound, inbound, or both"))?,
    };
    let picks = parse_refs(&body.picks, "pick")?;
    let seeds = parse_refs(&body.seeds, "seed")?;
    let mut bundle_ids = body.bundle_ids;
    if let Some(id) = body.bundle_id
        && !bundle_ids.contains(&id)
    {
        bundle_ids.push(id);
    }

    let components = parse_components(&body.components)?;
    let name = body
        .name
        .as_deref()
        .and_then(non_empty)
        .unwrap_or_else(|| DEFAULT_PLUGIN_NAME.to_owned());

    let options = BuildOptions {
        target,
        harness,
        name,
        title: body.title.as_deref().and_then(non_empty),
        catalog_name: app.service.catalog_name.clone(),
        base_model: body.base_model.as_deref().and_then(non_empty),
        components,
        mcp_command: body.mcp_command.as_deref().and_then(non_empty),
        mcp_url: body.mcp_url.as_deref().and_then(non_empty),
        tenant: app.service.tenant.clone(),
        web_url: body.web_url.as_deref().and_then(non_empty),
    };
    let selection = Selection {
        all: body.all,
        bundle_ids,
        concept_ids: body.concept_ids,
        tags: body.tags,
        types: body.types,
        query: body.query.as_deref().and_then(non_empty),
        verified_only: body.verified_only,
        limit: body.limit,
        picks,
        stale_policy,
        seeds,
        relation_types: body.relation_types,
        direction,
        hops: body.hops,
        require_closure: body.require_closure,
    };
    Ok((options, selection))
}

fn resolve_target_and_harness(
    target_raw: Option<&str>,
    kind_raw: Option<&str>,
    agent_raw: Option<&str>,
    skills_dir: Option<&str>,
    explicit_harness: Option<CustomHarness>,
) -> Result<(Target, Option<CustomHarness>), ApiError> {
    if let Some(harness) = explicit_harness {
        return Ok((Target::Custom, Some(harness)));
    }
    let candidate = target_raw
        .and_then(non_empty)
        .or_else(|| agent_raw.and_then(non_empty));
    match candidate {
        None => Ok((Target::AgentPlugin, None)),
        Some(id) if id == pgokf_workspace::CUSTOM_TARGET_ID => {
            let shape = match kind_raw.and_then(non_empty) {
                None => Shape::Skills,
                Some(raw) => Shape::parse(&raw)
                    .ok_or_else(|| ApiError::bad_request(format!("unknown shape {raw:?}")))?,
            };
            let label = agent_raw
                .and_then(non_empty)
                .unwrap_or_else(|| "Custom".to_owned());
            let dir = skills_dir.and_then(non_empty);
            let harness = CustomHarness::new(&label, shape, dir.as_deref())
                .map_err(|err| ApiError::bad_request(format!("invalid custom harness: {err}")))?;
            Ok((Target::Custom, Some(harness)))
        }
        Some(id) => {
            let target = Target::parse(&id)
                .ok_or_else(|| ApiError::bad_request(format!("unknown target {id:?}")))?;
            Ok((target, None))
        }
    }
}

fn parse_refs(entries: &[String], label: &str) -> Result<Vec<ConceptRef>, ApiError> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let joined = entries.join("\n");
    let (parsed, malformed) = ConceptRef::parse_entries(&joined);
    if let Some(bad) = malformed.first() {
        return Err(ApiError::bad_request(format!(
            "{label} {bad:?} is not of the form bundle_id:concept_id"
        )));
    }
    Ok(parsed)
}

fn parse_components(raw: &[String]) -> Result<Vec<Component>, ApiError> {
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let component = Component::parse(item).ok_or_else(|| {
            ApiError::bad_request(format!(
                "unknown component {item:?}; use mcp, guide, or tools"
            ))
        })?;
        if !out.contains(&component) {
            out.push(component);
        }
    }
    Ok(out)
}

pub(super) async fn preview(
    State(app): State<Shared>,
    session: Session,
    Json(body): Json<PluginBuildBody>,
) -> ApiResult {
    require_api_viewer(&session)?;
    let (options, selection) = parse_plugin_request(&app, body)?;
    if selection.is_empty() {
        return Err(ApiError::bad_request(
            "give a query, a bundle, a type, a tag, picks, seeds, or all=true to preview a plugin",
        ));
    }
    let detail = app.service.preview_plugin(&options, &selection).await?;
    Ok(Json(detail.report).into_response())
}

pub(super) async fn build_zip(
    State(app): State<Shared>,
    session: Session,
    Json(body): Json<PluginBuildBody>,
) -> ApiResult {
    require_api_viewer(&session)?;
    let (options, selection) = parse_plugin_request(&app, body)?;
    let built = app.service.build_plugin_zip(&options, &selection).await?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename=\"{}\"", built.filename))
                    .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
            ),
        ],
        built.bytes,
    )
        .into_response())
}

pub(super) async fn freshness(
    State(app): State<Shared>,
    session: Session,
    Json(body): Json<Value>,
) -> ApiResult {
    require_api_viewer(&session)?;
    let lockfile_json = match body.get("lockfile") {
        Some(Value::String(text)) => text.clone(),
        Some(other) => serde_json::to_string(other)
            .map_err(|err| ApiError::bad_request(format!("invalid lockfile JSON: {err}")))?,
        None => serde_json::to_string(&body)
            .map_err(|err| ApiError::bad_request(format!("invalid lockfile JSON: {err}")))?,
    };
    let report = app.service.check_plugin_freshness(&lockfile_json).await?;
    Ok(Json(report).into_response())
}
