// SPDX-License-Identifier: AGPL-3.0-only
//! `pgokf-service`: headless catalog data layer and application service for
//! the `pgokf` catalog.
//!
//! Contains zero Askama, Axum, or browser-cookie coupling so both `pgokf-web`
//! (standalone HTML UI + `/api/v1/*` JSON API) and future Rust service
//! consumers share one single source of truth for validation, lock ordering,
//! 4-eyes review, and catalog queries.

pub mod db;
pub mod identity;
pub mod links;
pub mod markdown;
pub mod mcp_tokens;
pub mod producer;
pub mod service;
pub mod store;
pub mod type_groups;
pub mod url;

pub use identity::{Principal, Role, valid_subject};
pub use service::{CatalogService, MAX_PLUGIN_BUILDS, ServiceError};
