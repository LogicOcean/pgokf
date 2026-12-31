// SPDX-License-Identifier: AGPL-3.0-only
//! Typed service-layer error classification independent of HTTP/Axum.

use std::fmt;

use crate::db::{self, Failure};
use crate::identity::Role;

/// Typed application error returned by [`crate::service::CatalogService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    /// Caller supplied malformed, missing, or rejected input (HTTP 400).
    BadRequest(String),
    /// Caller is not authenticated (HTTP 401).
    Unauthorized(String),
    /// Caller lacks permission or violated 4-eyes author separation (HTTP 403).
    Forbidden(String),
    /// Resource does not exist or is hidden from this tenant (HTTP 404).
    NotFound(String),
    /// Optimistic concurrency conflict or duplicate unique name (HTTP 409).
    Conflict(String),
    /// Upstream search/embeddings mode unavailable (HTTP 502).
    BadGateway(String),
    /// Writer pool, producer API, or plugin build slot unavailable (HTTP 503).
    Unavailable(String),
    /// Query or request exceeded statement budget (HTTP 504).
    GatewayTimeout(String),
    /// Unexpected internal or database error (HTTP 500).
    Internal(String),
}

impl ServiceError {
    /// Construct a `400 Bad Request` error.
    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }

    /// Construct a `401 Unauthorized` error.
    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::Unauthorized(message.into())
    }

    /// Construct a `403 Forbidden` error naming the required role.
    #[must_use]
    pub fn forbidden_role(role: Role) -> Self {
        Self::Forbidden(format!(
            "This needs the {} role; yours does not include it.",
            role.id()
        ))
    }

    /// Construct a `403 Forbidden` error with a custom message.
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::Forbidden(message.into())
    }

    /// Construct a non-disclosing `404 Not Found` error matching PGOKF wording.
    #[must_use]
    pub fn not_found(what: &str) -> Self {
        Self::NotFound(format!(
            "{what} is not visible to this session or does not exist."
        ))
    }

    /// Construct a `409 Conflict` error.
    #[must_use]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    /// Construct a `502 Bad Gateway` error.
    #[must_use]
    pub fn bad_gateway(message: impl Into<String>) -> Self {
        Self::BadGateway(message.into())
    }

    /// Construct a `503 Service Unavailable` error.
    #[must_use]
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable(message.into())
    }

    /// Construct a `504 Gateway Timeout` error.
    #[must_use]
    pub fn timeout() -> Self {
        Self::GatewayTimeout(
            "The catalog took too long to answer; try a narrower query.".to_owned(),
        )
    }

    /// Corresponding HTTP status code.
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::Unauthorized(_) => 401,
            Self::Forbidden(_) => 403,
            Self::NotFound(_) => 404,
            Self::Conflict(_) => 409,
            Self::Internal(_) => 500,
            Self::BadGateway(_) => 502,
            Self::Unavailable(_) => 503,
            Self::GatewayTimeout(_) => 504,
        }
    }

    /// User-facing error message.
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::BadRequest(msg)
            | Self::Unauthorized(msg)
            | Self::Forbidden(msg)
            | Self::NotFound(msg)
            | Self::Conflict(msg)
            | Self::Internal(msg)
            | Self::BadGateway(msg)
            | Self::Unavailable(msg)
            | Self::GatewayTimeout(msg) => msg,
        }
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ServiceError {}

impl From<anyhow::Error> for ServiceError {
    fn from(error: anyhow::Error) -> Self {
        eprintln!("pgokf-service: request failed: {error:#}");
        match db::classify(&error) {
            Failure::Busy => {
                Self::Unavailable("The catalog is busy; try again in a moment.".to_owned())
            }
            Failure::Timeout => Self::timeout(),
            Failure::InvalidInput => Self::BadRequest(
                db::db_message(&error)
                    .unwrap_or_else(|| "The catalog rejected a request value.".to_owned()),
            ),
            Failure::Other => {
                Self::Internal("The catalog query failed; the server log has the cause.".to_owned())
            }
        }
    }
}

/// Whether an error chain carries a specific `PostgreSQL` `SQLSTATE`.
#[must_use]
pub fn is_sql_state(error: &anyhow::Error, code: &str) -> bool {
    db::sql_state(error)
        .as_ref()
        .is_some_and(|state| state.code() == code)
}

/// Classify a `pgokf_workspace` failure: database faults keep their catalog
/// classification; selection/lockfile/assembly errors become `400 Bad Request`.
#[must_use]
pub fn workspace_error(error: anyhow::Error) -> ServiceError {
    if error
        .chain()
        .any(|cause| cause.downcast_ref::<tokio_postgres::Error>().is_some())
        || db::classify(&error) != Failure::Other
    {
        ServiceError::from(error)
    } else {
        ServiceError::bad_request(format!("{error:#}"))
    }
}
