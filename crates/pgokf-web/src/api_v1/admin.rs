// SPDX-License-Identifier: AGPL-3.0-only
//! Admin `/api/v1/admin/*` handlers: bundles, MCP tokens (with `no-store`),
//! code registry, settings, and on-demand embedding sync.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use pgokf_companion::mcp_token::Role as McpRole;
use pgokf_service::db::BundleFile;
use pgokf_service::service::admin::RegisterRepositoryRequest;
use serde::Deserialize;

use crate::api_v1::{ApiError, ApiResult, Shared, no_store, require_api_role, require_api_writer};
use crate::auth::{Role, Session};

// ---- Bundles --------------------------------------------------------------

pub(super) async fn list_bundles(State(app): State<Shared>, session: Session) -> ApiResult {
    require_api_role(&session, Role::Admin)?;
    let report = app.service.list_admin_bundles().await?;
    Ok(Json(report).into_response())
}

#[derive(Debug, Deserialize)]
struct CreateBundleFile {
    path: String,
    content: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct AdminBundleMutation {
    action: String,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    path: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    cadence: String,
    #[serde(default)]
    custom_cron: String,
    #[serde(default)]
    files: Vec<CreateBundleFile>,
}

pub(super) async fn mutate_bundles(
    State(app): State<Shared>,
    session: Session,
    Json(body): Json<AdminBundleMutation>,
) -> ApiResult {
    let who = require_api_writer(&app, &session, Role::Admin)?;
    let require_id = || {
        body.id
            .ok_or_else(|| ApiError::bad_request("Choose a bundle id."))
    };
    let response = match body.action.as_str() {
        "refresh" => {
            let outcome = app.service.refresh_bundle(require_id()?).await?;
            serde_json::json!({
                "action": "refresh",
                "outcome": outcome,
            })
        }
        "enable" | "disable" => {
            let id = require_id()?;
            let enabled = body.action == "enable";
            app.service.set_bundle_enabled(id, enabled).await?;
            serde_json::json!({
                "action": body.action,
                "bundle_id": id,
                "enabled": enabled,
            })
        }
        "retire" | "unretire" => {
            let id = require_id()?;
            let retire = body.action == "retire";
            app.service.retire_bundle(id, retire).await?;
            serde_json::json!({
                "action": body.action,
                "bundle_id": id,
                "retired": retire,
            })
        }
        "unregister" => {
            let id = require_id()?;
            app.service.unregister_bundle(id).await?;
            serde_json::json!({
                "action": "unregister",
                "bundle_id": id,
            })
        }
        "cadence" => {
            let id = require_id()?;
            let notice = app
                .service
                .set_bundle_cadence(id, &body.cadence, &body.custom_cron)
                .await?;
            serde_json::json!({
                "action": "cadence",
                "bundle_id": id,
                "message": notice,
            })
        }
        "register" => {
            let outcome = app
                .service
                .register_directory_bundle(&body.path, Some(&body.name))
                .await?;
            serde_json::json!({
                "action": "register",
                "outcome": outcome,
            })
        }
        "create" => {
            let files: Vec<BundleFile> = body
                .files
                .into_iter()
                .map(|f| BundleFile {
                    path: f.path,
                    bytes: f.content.into_bytes(),
                })
                .collect();
            let outcome = app
                .service
                .create_content_bundle(&who, &body.name, files)
                .await?;
            serde_json::json!({
                "action": "create",
                "outcome": outcome,
            })
        }
        other => {
            return Err(ApiError::bad_request(format!("Unknown action {other:?}.")));
        }
    };
    eprintln!(
        "pgokf-web: {} api_v1 {} bundle {:?}",
        who.actor(),
        body.action,
        body.id
    );
    Ok(Json(response).into_response())
}

// ---- MCP Tokens -----------------------------------------------------------

pub(super) async fn list_tokens(State(app): State<Shared>, session: Session) -> ApiResult {
    require_api_role(&session, Role::Admin)?;
    let roles: Vec<&str> = McpRole::all().iter().map(|r| r.id()).collect();
    match app.service.mcp_tokens.as_ref() {
        Some(store) => {
            let tokens = store
                .list()
                .await
                .map_err(pgokf_service::ServiceError::from)?;
            Ok(Json(serde_json::json!({
                "managed": true,
                "tenant": store.tenant(),
                "roles": roles,
                "tokens": tokens,
            }))
            .into_response())
        }
        None => Ok(Json(serde_json::json!({
            "managed": false,
            "tenant": app.service.tenant,
            "roles": roles,
            "tokens": [],
        }))
        .into_response()),
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct MintTokenBody {
    name: String,
    role: String,
}

pub(super) async fn mint_token(
    State(app): State<Shared>,
    session: Session,
    Json(body): Json<MintTokenBody>,
) -> ApiResult {
    let who = require_api_role(&session, Role::Admin)?;
    let (token, record) = app
        .service
        .mint_mcp_token(&body.name, &body.role, &who)
        .await?;
    let response = (
        StatusCode::CREATED,
        Json(serde_json::json!({
            "token": token,
            "record": record,
        })),
    )
        .into_response();
    Ok(no_store(response))
}

pub(super) async fn revoke_token(
    State(app): State<Shared>,
    session: Session,
    Path(name): Path<String>,
) -> ApiResult {
    let who = require_api_role(&session, Role::Admin)?;
    app.service.revoke_mcp_token(&name, &who).await?;
    Ok(Json(serde_json::json!({
        "revoked": true,
        "name": name.trim(),
    }))
    .into_response())
}

// ---- Code Registry --------------------------------------------------------

pub(super) async fn list_registry(State(app): State<Shared>, session: Session) -> ApiResult {
    require_api_role(&session, Role::Admin)?;
    let report = app.service.list_registry().await?;
    Ok(Json(report).into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct AdminRegistryMutation {
    #[serde(default)]
    action: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    remote: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    project: String,
    #[serde(default)]
    checkout_path: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    secret: String,
    #[serde(default)]
    poll_interval: Option<i32>,
}

pub(super) async fn mutate_registry(
    State(app): State<Shared>,
    session: Session,
    Json(body): Json<AdminRegistryMutation>,
) -> ApiResult {
    let who = require_api_role(&session, Role::Admin)?;
    let action = if body.action.is_empty() && !body.remote.trim().is_empty() {
        "register"
    } else {
        body.action.as_str()
    };
    match action {
        "register" => {
            let outcome = app
                .service
                .register_repository(
                    &who,
                    &RegisterRepositoryRequest {
                        remote: body.remote,
                        branch: body.branch,
                        project: body.project,
                        checkout_path: body.checkout_path,
                        credential_label: body.label,
                        credential_kind: body.kind,
                        credential_secret: body.secret,
                    },
                )
                .await?;
            Ok((StatusCode::CREATED, Json(outcome)).into_response())
        }
        "pause" => {
            let message = app
                .service
                .set_repository_paused(&who, &body.id, true)
                .await?;
            Ok(Json(serde_json::json!({ "action": "pause", "message": message })).into_response())
        }
        "resume" => {
            let message = app
                .service
                .set_repository_paused(&who, &body.id, false)
                .await?;
            Ok(Json(serde_json::json!({ "action": "resume", "message": message })).into_response())
        }
        "poll" => {
            let seconds = body
                .poll_interval
                .ok_or_else(|| ApiError::bad_request("poll_interval is required."))?;
            let message = app
                .service
                .set_repository_poll_interval(&who, &body.id, seconds)
                .await?;
            Ok(Json(serde_json::json!({ "action": "poll", "message": message })).into_response())
        }
        other => Err(ApiError::bad_request(format!("Unknown action {other:?}."))),
    }
}

pub(super) async fn registry_detail(
    State(app): State<Shared>,
    session: Session,
    Path(id): Path<String>,
) -> ApiResult {
    require_api_role(&session, Role::Admin)?;
    let report = app.service.registry_detail(&id).await?;
    Ok(Json(report).into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct AdminRepositoryDetailMutation {
    action: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    secret: String,
    #[serde(default)]
    poll_interval: Option<i32>,
}

pub(super) async fn mutate_registry_detail(
    State(app): State<Shared>,
    session: Session,
    Path(id): Path<String>,
    Json(body): Json<AdminRepositoryDetailMutation>,
) -> ApiResult {
    let who = require_api_role(&session, Role::Admin)?;
    match body.action.as_str() {
        "set-credential" => {
            let message = app
                .service
                .set_repository_credential(&who, &id, &body.label, &body.kind, &body.secret)
                .await?;
            Ok(Json(serde_json::json!({
                "action": "set-credential",
                "message": message,
            }))
            .into_response())
        }
        "remove-credential" => {
            let message = app.service.remove_repository_credential(&who, &id).await?;
            Ok(Json(serde_json::json!({
                "action": "remove-credential",
                "message": message,
            }))
            .into_response())
        }
        "pause" => {
            let message = app.service.set_repository_paused(&who, &id, true).await?;
            Ok(Json(serde_json::json!({ "action": "pause", "message": message })).into_response())
        }
        "resume" => {
            let message = app.service.set_repository_paused(&who, &id, false).await?;
            Ok(Json(serde_json::json!({ "action": "resume", "message": message })).into_response())
        }
        "poll" => {
            let seconds = body
                .poll_interval
                .ok_or_else(|| ApiError::bad_request("poll_interval is required."))?;
            let message = app
                .service
                .set_repository_poll_interval(&who, &id, seconds)
                .await?;
            Ok(Json(serde_json::json!({ "action": "poll", "message": message })).into_response())
        }
        other => Err(ApiError::bad_request(format!("Unknown action {other:?}."))),
    }
}

// ---- Settings & Embeddings Sync -------------------------------------------

pub(super) async fn settings(State(app): State<Shared>, session: Session) -> ApiResult {
    require_api_role(&session, Role::Admin)?;
    let report = app.service.admin_settings().await?;
    Ok(Json(report).into_response())
}

pub(super) async fn trigger_embeddings_sync(
    State(app): State<Shared>,
    session: Session,
) -> ApiResult {
    let who = require_api_role(&session, Role::Admin)?;
    app.service.trigger_embed_sync(&who)?;
    Ok(Json(serde_json::json!({
        "triggered": true,
        "message": "Embedding sync triggered.",
    }))
    .into_response())
}
