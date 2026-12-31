// SPDX-License-Identifier: AGPL-3.0-only
//! Human review & document authoring `/api/v1/*` handlers:
//! review queue, 4-eyes review decisions, document upload (JSON + multipart),
//! dry-run check, edit, and delete.

use axum::Json;
use axum::extract::{FromRequest, Multipart, Path, Request, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use pgokf_service::service::workflow::{
    ReviewDecision, UploadFile, UploadRequest, check_document as run_check_document,
};
use pgokf_service::service::{MAX_UPLOAD_FILES, non_empty};
use serde::Deserialize;

use crate::api_v1::{ApiError, ApiResult, Shared, require_api_writer};
use crate::auth::{Role, Session};

pub(super) async fn review_queue(State(app): State<Shared>, session: Session) -> ApiResult {
    require_api_writer(&app, &session, Role::Approver)?;
    let report = app.service.review_queue().await?;
    Ok(Json(report).into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct ReviewDecisionBody {
    decision: String,
    #[serde(default)]
    note: String,
    #[serde(default)]
    expected_hash: String,
}

pub(super) async fn review_concept(
    State(app): State<Shared>,
    session: Session,
    Path((bundle_id, concept_id)): Path<(i64, String)>,
    Json(body): Json<ReviewDecisionBody>,
) -> ApiResult {
    let who = require_api_writer(&app, &session, Role::Approver)?;
    let decision = ReviewDecision::parse(&body.decision)
        .ok_or_else(|| ApiError::bad_request("Choose approve or send-back."))?;
    let note = non_empty(&body.note);
    let expected_hash = non_empty(&body.expected_hash);
    let outcome = app
        .service
        .review_concept(
            &who,
            bundle_id,
            &concept_id,
            decision,
            note.as_deref(),
            expected_hash.as_deref(),
        )
        .await?;
    Ok(Json(outcome).into_response())
}

#[derive(Debug, Deserialize)]
struct UploadJsonFile {
    name: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct UploadJsonBody {
    #[serde(default)]
    bundle: Option<i64>,
    #[serde(default)]
    new_bundle: Option<String>,
    #[serde(default)]
    directory: String,
    #[serde(default)]
    files: Vec<UploadJsonFile>,
}

pub(super) async fn upload_documents(
    State(app): State<Shared>,
    session: Session,
    request: Request,
) -> ApiResult {
    let who = require_api_writer(&app, &session, Role::Uploader)?;
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let upload_req = if content_type.starts_with("multipart/form-data") {
        let multipart = Multipart::from_request(request, &app)
            .await
            .map_err(|err| {
                let status = if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                };
                ApiError::new(status, format!("The upload could not be read: {err}"))
            })?;
        parse_multipart_upload(multipart).await?
    } else {
        let Json(body) = Json::<UploadJsonBody>::from_request(request, &app)
            .await
            .map_err(|err| {
                let status = if err.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                };
                ApiError::new(status, format!("Invalid upload JSON: {err}"))
            })?;
        UploadRequest {
            bundle_id: body.bundle,
            new_bundle: body.new_bundle.as_deref().and_then(non_empty),
            directory: body.directory,
            files: body
                .files
                .into_iter()
                .map(|f| UploadFile {
                    name: f.name,
                    bytes: f.content.into_bytes(),
                })
                .collect(),
        }
    };

    let outcome = app.service.upload_documents(&who, upload_req).await?;
    Ok(Json(outcome).into_response())
}

async fn parse_multipart_upload(mut multipart: Multipart) -> Result<UploadRequest, ApiError> {
    let mut bundle_raw = String::new();
    let mut new_bundle = String::new();
    let mut directory = String::new();
    let mut files = Vec::new();
    let bad = |e: axum::extract::multipart::MultipartError| {
        let status = if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        };
        ApiError::new(status, format!("The upload could not be read: {e}"))
    };
    while let Some(field) = multipart.next_field().await.map_err(bad)? {
        match field.name().unwrap_or("") {
            "bundle" => bundle_raw = field.text().await.map_err(bad)?,
            "new_bundle" => new_bundle = field.text().await.map_err(bad)?,
            "directory" => directory = field.text().await.map_err(bad)?,
            "files" => {
                let name = field.file_name().unwrap_or("").to_owned();
                let bytes = field.bytes().await.map_err(bad)?;
                if !name.is_empty() && !bytes.is_empty() {
                    files.push(UploadFile {
                        name,
                        bytes: bytes.to_vec(),
                    });
                }
                if files.len() > MAX_UPLOAD_FILES {
                    return Err(ApiError::bad_request(format!(
                        "At most {MAX_UPLOAD_FILES} documents per upload."
                    )));
                }
            }
            _ => {}
        }
    }
    let bundle_id = match non_empty(&bundle_raw) {
        None => None,
        Some(raw) => Some(
            raw.parse::<i64>()
                .map_err(|_| ApiError::bad_request("Choose a bundle."))?,
        ),
    };
    Ok(UploadRequest {
        bundle_id,
        new_bundle: non_empty(&new_bundle),
        directory,
        files,
    })
}

#[derive(Debug, Deserialize)]
pub(super) struct CheckDocumentBody {
    source: String,
    #[serde(default)]
    path: Option<String>,
}

pub(super) async fn check_document(
    State(app): State<Shared>,
    session: Session,
    Json(body): Json<CheckDocumentBody>,
) -> ApiResult {
    require_api_writer(&app, &session, Role::Editor)?;
    let path = body
        .path
        .as_deref()
        .and_then(non_empty)
        .unwrap_or_else(|| "document.md".to_owned());
    let result = run_check_document(&path, &body.source);
    Ok(Json(result).into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct EditDocumentBody {
    content: String,
}

pub(super) async fn edit_document(
    State(app): State<Shared>,
    session: Session,
    Path((bundle_id, concept_id)): Path<(i64, String)>,
    Json(body): Json<EditDocumentBody>,
) -> ApiResult {
    let who = require_api_writer(&app, &session, Role::Editor)?;
    let outcome = app
        .service
        .edit_document(&who, bundle_id, &concept_id, &body.content)
        .await?;
    Ok(Json(outcome).into_response())
}

pub(super) async fn delete_document(
    State(app): State<Shared>,
    session: Session,
    Path((bundle_id, concept_id)): Path<(i64, String)>,
) -> ApiResult {
    let who = require_api_writer(&app, &session, Role::Editor)?;
    let (path, outcome) = app
        .service
        .delete_document(&who, bundle_id, &concept_id)
        .await?;
    Ok(Json(serde_json::json!({
        "bundle_id": bundle_id,
        "path": path,
        "outcome": outcome,
    }))
    .into_response())
}
