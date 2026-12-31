// SPDX-License-Identifier: AGPL-3.0-only
//! Versioned JSON Service API (`/api/v1/*`) backed directly by
//! [`pgokf_service::CatalogService`].
//!
//! Every route returns structured JSON (or raw binary attachments for
//! `/source`, `/resource`, and `/plugins/build.zip`). Error responses ALWAYS
//! use the JSON envelope `{"error":{"status":<u16>,"message":"..."}}` and
//! NEVER return HTML `303 See Other` login redirects.

mod admin;
mod catalog;
mod plugins;
mod workflow;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use pgokf_service::ServiceError;
use pgokf_service::service::UPLOAD_LIMIT;

use crate::auth::{Mode, Principal, Role, Session};
use crate::routes::App;

pub(crate) type Shared = Arc<App>;
pub(crate) type ApiResult<T = Response> = Result<T, ApiError>;

/// Structured JSON error returned by every `/api/v1/*` endpoint.
#[derive(Debug)]
pub(crate) struct ApiError {
    pub(crate) status: StatusCode,
    pub(crate) message: String,
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub(crate) fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message)
    }

    pub(crate) fn forbidden_role(role: Role) -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            format!(
                "This needs the {} role; yours does not include it.",
                role.id()
            ),
        )
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, message)
    }
}

impl From<ServiceError> for ApiError {
    fn from(error: ServiceError) -> Self {
        let status =
            StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Self {
            status,
            message: error.message().to_owned(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = serde_json::json!({
            "error": {
                "status": self.status.as_u16(),
                "message": self.message,
            }
        });
        (self.status, Json(body)).into_response()
    }
}

/// Gate a `/api/v1/*` endpoint on authentication and minimum [`Role`], returning
/// JSON `401` / `403` (never an HTML redirect).
pub(crate) fn require_api_role(session: &Session, required: Role) -> Result<Principal, ApiError> {
    let Some(person) = &session.principal else {
        return Err(ApiError::unauthorized("Authentication required."));
    };
    if !person.role.allows(required) {
        return Err(ApiError::forbidden_role(required));
    }
    Ok(person.clone())
}

/// Gate a `/api/v1/*` read endpoint: allows anonymous `Role::Viewer` when the
/// server runs in `Mode::None`, otherwise requires an authenticated principal
/// holding `Role::Viewer` (returning JSON `401` if unauthenticated).
pub(crate) fn require_api_viewer(session: &Session) -> Result<Option<Principal>, ApiError> {
    match (&session.principal, session.mode) {
        (Some(person), _) => Ok(Some(person.clone())),
        (None, Mode::None) => Ok(None),
        (None, _) => Err(ApiError::unauthorized("Authentication required.")),
    }
}

/// Gate a `/api/v1/*` mutating endpoint on authentication (`401`), minimum
/// [`Role`] (`403`), and writer pool availability (`503`).
pub(crate) fn require_api_writer(
    app: &App,
    session: &Session,
    required: Role,
) -> Result<Principal, ApiError> {
    let person = require_api_role(session, required)?;
    if app.service.writer.is_none() {
        return Err(ApiError::unavailable(
            "The human workflow is off: this server has no writer connection (OKF_PG_WRITER_URL).",
        ));
    }
    Ok(person)
}

/// Attach `Cache-Control: no-store` to responses carrying one-time secrets.
pub(crate) fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Build the `/api/v1` sub-router (mounted at `/api/v1` inside `routes::router`).
pub(crate) fn router() -> Router<Shared> {
    let upload_routes = Router::new()
        .route("/documents/upload", post(workflow::upload_documents))
        .route(
            "/documents/{bundle_id}/{*concept_id}",
            put(workflow::edit_document).delete(workflow::delete_document),
        )
        .layer(DefaultBodyLimit::max(UPLOAD_LIMIT));

    Router::new()
        // Overview, search, bundles, concepts, graph, status
        .route("/overview", get(catalog::overview))
        .route("/search", get(catalog::search))
        .route("/bundles", get(catalog::bundles))
        .route("/bundles/{id}", get(catalog::bundle_detail))
        .route("/bundles/{id}/tree", get(catalog::bundle_tree))
        .route(
            "/concepts/{bundle_id}/{*concept_id}",
            get(catalog::concept_detail),
        )
        .route(
            "/source/{bundle_id}/{*concept_id}",
            get(catalog::concept_source),
        )
        .route(
            "/resource/{bundle_id}/{*concept_id}",
            get(catalog::concept_resource),
        )
        .route("/graph", get(catalog::catalog_graph))
        .route(
            "/graph/{bundle_id}/{*concept_id}",
            get(catalog::concept_graph),
        )
        .route("/status", get(catalog::status))
        // Plugins
        .route("/plugins/targets", get(plugins::list_targets))
        .route("/plugins/preview", post(plugins::preview))
        .route("/plugins/build.zip", post(plugins::build_zip))
        .route("/plugins/freshness", post(plugins::freshness))
        // Review & document check
        .route("/review", get(workflow::review_queue))
        .route(
            "/review/{bundle_id}/{*concept_id}",
            post(workflow::review_concept),
        )
        .route("/documents/check", post(workflow::check_document))
        .merge(upload_routes)
        // Admin
        .route(
            "/admin/bundles",
            get(admin::list_bundles).post(admin::mutate_bundles),
        )
        .route(
            "/admin/tokens",
            get(admin::list_tokens).post(admin::mint_token),
        )
        .route("/admin/tokens/{id}", delete(admin::revoke_token))
        .route(
            "/admin/registry",
            get(admin::list_registry).post(admin::mutate_registry),
        )
        .route(
            "/admin/registry/{id}",
            get(admin::registry_detail).post(admin::mutate_registry_detail),
        )
        .route("/admin/settings", get(admin::settings))
        .route(
            "/admin/embeddings/sync",
            post(admin::trigger_embeddings_sync),
        )
        .fallback(api_not_found)
}

async fn api_not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "This API endpoint does not exist.")
}
