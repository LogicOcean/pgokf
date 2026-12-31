// SPDX-License-Identifier: AGPL-3.0-only
//! Workspace plugin target catalog, preview, `.zip` archive build, and
//! `okf-workspace.lock` freshness verification.

use std::collections::BTreeMap;

use pgokf_workspace::{
    BuildOptions, Component, ConceptRecord, PluginCheck, Profile, ResourceFile, Selection, Shape,
    StalePolicy, drop_packaged_resources,
};
use serde::Serialize;
use serde_json::Value;

use crate::service::CatalogService;
use crate::service::error::{ServiceError, workspace_error};

/// Serializable metadata for one workspace shape (`agent-plugin`, `skills`, etc.).
#[derive(Debug, Clone, Serialize)]
pub struct PluginShapeInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
}

/// Serializable metadata for one registered harness target profile.
#[derive(Debug, Clone, Serialize)]
pub struct PluginTargetInfo {
    pub id: &'static str,
    pub label: &'static str,
    pub short_label: String,
    pub shape: &'static str,
    pub shape_label: &'static str,
    pub root: String,
    pub notes: &'static str,
    pub supports_mcp: bool,
}

/// Complete plugin target catalog returned by [`list_plugin_targets`].
#[derive(Debug, Clone, Serialize)]
pub struct PluginTargetsCatalog {
    pub shapes: Vec<PluginShapeInfo>,
    pub targets: Vec<PluginTargetInfo>,
}

/// Summary of one selected concept in a plugin preview.
#[derive(Debug, Clone, Serialize)]
pub struct PluginPreviewConcept {
    pub bundle_id: i64,
    pub bundle_name: String,
    pub concept_id: String,
    pub path: String,
    pub title: Option<String>,
    #[serde(rename = "type")]
    pub concept_type: Option<String>,
    pub is_package: bool,
}

/// Serializable preview of a plugin build.
#[derive(Debug, Clone, Serialize)]
pub struct PluginPreviewReport {
    pub description: String,
    pub truncated: bool,
    pub stale_count: usize,
    pub excluded_count: usize,
    pub root: String,
    pub index_file: String,
    pub file_paths: Vec<String>,
    pub mcp_note: Option<String>,
    pub mcp_call: String,
    pub package_count: usize,
    pub target_label: String,
    pub install_note: String,
    pub concepts: Vec<PluginPreviewConcept>,
}

/// Full preview payload including raw [`ConceptRecord`]s for Askama rendering.
pub struct PluginPreviewDetail {
    pub report: PluginPreviewReport,
    pub records: Vec<ConceptRecord>,
}

/// Built plugin archive bytes and suggested filename.
#[derive(Debug, Clone)]
pub struct PluginZipResult {
    pub filename: String,
    pub bytes: Vec<u8>,
}

fn short_label(label: &str) -> &str {
    label
        .split_once(" (")
        .map_or(label, |(head, _)| head)
        .trim()
}

/// List all workspace shapes and registered target profiles.
#[must_use]
pub fn list_plugin_targets() -> PluginTargetsCatalog {
    let shapes = Shape::all()
        .iter()
        .map(|shape| PluginShapeInfo {
            id: shape.id(),
            label: shape.label(),
            description: shape.description(),
        })
        .collect();
    let targets = Profile::all()
        .iter()
        .map(|p| PluginTargetInfo {
            id: p.id,
            label: p.label,
            short_label: short_label(p.label).to_owned(),
            shape: p.shape.id(),
            shape_label: p.shape.label(),
            root: match p.shape {
                Shape::AgentPlugin => "<name>/plugin.json".to_owned(),
                _ if p.root.is_empty() => "workspace root".to_owned(),
                _ => format!("{}/", p.root),
            },
            notes: p.notes,
            supports_mcp: p.mcp.is_some(),
        })
        .collect();
    PluginTargetsCatalog { shapes, targets }
}

/// Human-readable unpack/install instructions for a built plugin.
#[must_use]
pub fn install_note(profile: &Profile<'_>, name: &str, remote: bool) -> String {
    if profile.shape != Shape::AgentPlugin {
        return "Unpack at the workspace root.".to_owned();
    }
    let credential = if remote {
        "the specification forbids a credential in a package, so give your client the endpoint's \
         bearer token itself"
    } else {
        "write OKF_PG_URL into pgokf.env under the client's plugin data directory"
    };
    format!(
        "Unpack anywhere and install the {name}/ directory with your agent's plugin command \
         (a plugin.json, skills/, and mcp.json as the Agent Plugins Specification defines \
         them); then, if the MCP entry is included, {credential}."
    )
}

/// Human-readable explanation of where the MCP configuration file is written.
#[must_use]
pub fn mcp_note(profile: &Profile<'_>, name: &str, remote: bool) -> String {
    let Some(spec) = profile.mcp else {
        return "This target has no MCP configuration; the guide points at the JSON API instead."
            .to_owned();
    };
    let (path, auto_loaded) = spec.location(remote);
    let path = if profile.shape == Shape::AgentPlugin {
        format!("{}/{path}", pgokf_workspace::slug(name))
    } else {
        path.to_owned()
    };
    let where_it_goes = match spec.merge_target(remote) {
        None if auto_loaded => format!("{path}, which {} loads from the workspace", profile.label),
        None => format!("{path}; merge it into the harness's own configuration"),
        Some(target) => format!("{path}; merge it into the harness's own {target}"),
    };
    if remote {
        format!(
            "The entry points {} at the endpoint you gave and is written to {where_it_goes}. \
             The bearer token is never written into the tree.",
            profile.label
        )
    } else {
        format!("The MCP server entry is written to {where_it_goes}.")
    }
}

/// Pre-validate `okf-workspace.lock` JSON structure before checking out a DB connection.
fn prevalidate_lockfile(lockfile_json: &str) -> Result<(), ServiceError> {
    let trimmed = lockfile_json.trim();
    if trimmed.is_empty() {
        return Err(ServiceError::bad_request(
            "Lockfile content is empty; provide an okf-workspace.lock JSON document.",
        ));
    }
    let lock: Value = serde_json::from_str(trimmed).map_err(|e| {
        ServiceError::bad_request(format!("the lock content is not valid JSON: {e}"))
    })?;
    let bundles = lock
        .pointer("/catalog/bundles")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ServiceError::bad_request("not an okf-workspace.lock: no catalog.bundles list")
        })?;
    for entry in bundles {
        if entry.get("id").and_then(Value::as_i64).is_none() {
            return Err(ServiceError::bad_request(
                "a lockfile bundle entry has no integer id",
            ));
        }
    }
    Ok(())
}

fn build_mcp_call_json(options: &BuildOptions, selection: &Selection) -> String {
    let mut mcp_args = serde_json::json!({
        "target": options.target.id(),
        "harness": options.harness,
        "name": pgokf_workspace::slug(&options.name),
        "all": selection.all,
        "bundle_ids": selection.bundle_ids,
        "types": selection.types,
        "tags": selection.tags,
        "concept_ids": selection.concept_ids,
        "picks": selection.picks.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "seeds": selection.seeds.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "relation_types": selection.relation_types,
        "require_closure": selection.require_closure,
        "query": selection.query,
        "verified_only": selection.verified_only,
        "limit": selection.effective_limit(),
        "components": options.components.iter().map(|c| c.id()).collect::<Vec<_>>(),
        "mcp_command": options.mcp_command,
        "mcp_url": options.mcp_url,
        "web_url": options.web_url,
        "output_dir": "/path/to/your/workspace",
    });
    if selection.stale_policy == StalePolicy::Exclude {
        mcp_args["stale_policy"] = Value::String("exclude".to_owned());
    }
    if !selection.seeds.is_empty() {
        mcp_args["direction"] = Value::String(selection.direction.id().to_owned());
        mcp_args["hops"] = serde_json::json!(selection.effective_hops());
    }
    let mcp_args = match mcp_args {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| {
                    !matches!(v, Value::Null)
                        && !v.as_array().is_some_and(Vec::is_empty)
                        && v != &Value::Bool(false)
                })
                .collect(),
        ),
        other => other,
    };
    serde_json::to_string_pretty(&serde_json::json!({
        "name": "build_workspace_plugin",
        "arguments": mcp_args,
    }))
    .unwrap_or_default()
}

impl CatalogService {
    /// Preview a plugin build without auditing source downloads, bounded by
    /// [`CatalogService::builds`] (`MAX_PLUGIN_BUILDS = 2`).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::Unavailable`] when all build slots are busy,
    /// [`ServiceError::BadRequest`] on invalid selection/options, or catalog errors.
    pub async fn preview_plugin(
        &self,
        options: &BuildOptions,
        selection: &Selection,
    ) -> Result<PluginPreviewDetail, ServiceError> {
        let _building = self.builds.try_acquire().map_err(|_| {
            ServiceError::unavailable(
                "The catalog is busy building plugins; try again in a moment.",
            )
        })?;
        let mut client = self.db.checkout().await?;
        let (mut concepts, snapshot, report) =
            pgokf_workspace::resolve_in_transaction(client.client_mut(), selection)
                .await
                .map_err(workspace_error)?;
        client.finish();
        let truncated = concepts.len() >= selection.effective_limit();
        drop_packaged_resources(&mut concepts);
        self.placeholder_contents(&mut concepts).await?;
        let profile = options.profile().map_err(workspace_error)?;
        let plugin = if concepts.is_empty() {
            None
        } else {
            Some(
                pgokf_workspace::assemble_with_report(
                    options, selection, &snapshot, &concepts, &report,
                )
                .map_err(workspace_error)?,
            )
        };
        for c in &mut concepts {
            c.bytes.clear();
        }
        let remote = options
            .mcp_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        let with_mcp = options.components.contains(&Component::Mcp);
        let concept_summaries: Vec<PluginPreviewConcept> = concepts
            .iter()
            .map(|c| PluginPreviewConcept {
                bundle_id: c.bundle_id,
                bundle_name: c.bundle_name.clone(),
                concept_id: c.concept_id.clone(),
                path: c.path.clone(),
                title: c.title.clone(),
                concept_type: c.concept_type.clone(),
                is_package: c.package.is_some(),
            })
            .collect();
        let report = PluginPreviewReport {
            description: selection.describe(),
            truncated,
            stale_count: plugin.as_ref().map_or(0, |p| p.warnings.len()),
            excluded_count: plugin.as_ref().map_or(0, |p| p.excluded.len()),
            root: plugin.as_ref().map(|p| p.root.clone()).unwrap_or_default(),
            index_file: plugin
                .as_ref()
                .and_then(|p| p.files.first().map(|f| f.path.clone()))
                .unwrap_or_default(),
            file_paths: plugin
                .as_ref()
                .map(|p| p.files.iter().map(|f| f.path.clone()).collect())
                .unwrap_or_default(),
            mcp_note: with_mcp.then(|| mcp_note(&profile, &options.name, remote)),
            mcp_call: build_mcp_call_json(options, selection),
            package_count: plugin.as_ref().map_or(0, |p| p.package_count),
            target_label: profile.label.to_owned(),
            install_note: install_note(&profile, &options.name, remote),
            concepts: concept_summaries,
        };
        Ok(PluginPreviewDetail {
            report,
            records: concepts,
        })
    }

    async fn placeholder_contents(
        &self,
        concepts: &mut [ConceptRecord],
    ) -> Result<(), ServiceError> {
        let packages: Vec<(i64, String)> = concepts
            .iter()
            .filter(|c| c.package.is_some())
            .map(|c| (c.bundle_id, c.concept_id.clone()))
            .collect();
        let mut listings = if packages.is_empty() {
            BTreeMap::new()
        } else {
            self.db.package_resources(&packages).await?
        };
        for c in concepts.iter_mut() {
            c.bytes = vec![b'\n'];
            if let Some(package) = &mut c.package {
                package.resources = listings
                    .remove(&(c.bundle_id, c.concept_id.clone()))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| ResourceFile {
                        concept_id: r.concept_id,
                        class: r.class,
                        path: r.path,
                        sha256: r.sha256,
                        file_hash: String::new(),
                        bytes: vec![b'\n'],
                    })
                    .collect();
            }
        }
        Ok(())
    }

    /// Build a complete workspace plugin archive (`.zip`), bounded by
    /// [`CatalogService::builds`] (`MAX_PLUGIN_BUILDS = 2`).
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] on empty/invalid selection,
    /// [`ServiceError::Unavailable`] when all build slots are busy, or catalog errors.
    pub async fn build_plugin_zip(
        &self,
        options: &BuildOptions,
        selection: &Selection,
    ) -> Result<PluginZipResult, ServiceError> {
        if selection.is_empty() {
            return Err(ServiceError::bad_request(
                "give a query, a bundle, a type, a tag, or concept ids to build a plugin",
            ));
        }
        let _building = self.builds.try_acquire().map_err(|_| {
            ServiceError::unavailable(
                "The catalog is busy building plugins; try again in a moment.",
            )
        })?;
        let mut client = self.db.checkout().await?;
        let plugin = pgokf_workspace::build_in_transaction(client.client_mut(), options, selection)
            .await
            .map_err(workspace_error)?;
        client.finish();
        let bytes = pgokf_workspace::zip(&plugin)?;
        let filename = format!("{}-{}.zip", plugin.name, plugin.target);
        Ok(PluginZipResult { filename, bytes })
    }

    /// Compare an `okf-workspace.lock` document against the live catalog.
    ///
    /// # Errors
    ///
    /// Returns [`ServiceError::BadRequest`] if `lockfile_json` is empty or
    /// malformed, or a catalog error if checking out or querying fails.
    pub async fn check_plugin_freshness(
        &self,
        lockfile_json: &str,
    ) -> Result<PluginCheck, ServiceError> {
        prevalidate_lockfile(lockfile_json)?;
        let client = self.db.checkout().await?;
        let result = pgokf_workspace::check_plugin_freshness(client.client(), lockfile_json)
            .await
            .map_err(workspace_error)?;
        client.finish();
        Ok(result)
    }
}
