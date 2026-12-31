## ADDED Requirements

### Requirement: Headless `pgokf-service` Crate Boundary
The workspace SHALL provide a `crates/pgokf-service` library crate containing PGOKF's catalog repository (`db`), document store confinement (`store`), type grouping (`type_groups`), link resolution (`links`), Markdown sanitization (`markdown`), MCP token management (`mcp_tokens`), code-registry producer client (`producer`), URL encoding (`url`), core identity types (`Role`, `Principal`, `valid_subject`), and `CatalogService` orchestration with zero Askama, Axum, or browser-cookie dependencies.

#### Scenario: Standalone `pgokf-web` delegates to `pgokf-service` with zero UI regression
- **WHEN** `pgokf-web` renders HTML pages or htmx partials for overview, search, bundles, bundle detail, concept detail, graph, plugins, review, upload, edit, status, and admin
- **THEN** all domain queries, validations, 4-eyes checks, and mutations execute through `pgokf-service` and all existing `pgokf-web` tests continue to pass unchanged.

#### Scenario: `pgokf-service` enforces `#![forbid(unsafe_code)]` and `clippy::pedantic`
- **WHEN** the workspace is built and linted with `-D warnings`
- **THEN** `pgokf-service` compiles cleanly under Rust Edition 2024 with zero unsafe code and zero clippy warnings.

### Requirement: Read and Discovery Service Operations
`CatalogService` SHALL expose typed Rust operations for overview telemetry, faceted lexical/hybrid/semantic/filter-only search, bundle listing and detail, full concept detail with source/resource downloads, catalog and neighborhood graph JSON, plugin builds and freshness checks, and diagnostics status.

#### Scenario: Plugin lockfile freshness check validates `okf-workspace.lock`
- **WHEN** a caller submits `okf-workspace.lock` contents to `CatalogService::check_plugin_freshness`
- **THEN** `CatalogService` executes `pgokf_workspace::check_plugin_freshness` against the pooled reader connection and returns the structured `PluginCheck` report (or `ServiceError::BadRequest` on malformed lockfile).

### Requirement: Write, Review, and Admin Service Operations
`CatalogService` SHALL expose typed Rust operations for 4-eyes review queue listing and decisions, document upload / dry-run check / edit / delete, and administrative workflows (bundle registration/cadence/refresh/state/unregister, MCP token list/mint/revoke, code registry management, and settings/embedding sync).

#### Scenario: 4-eyes review enforces optimistic locking and author separation
- **WHEN** an approver submits an `approve` decision whose `expected_hash` does not match the current `file_hash` OR whose `Principal::actor()` matches the document's `generated` actor
- **THEN** `CatalogService` rejects the request fail-closed with `ServiceError::Conflict` (hash mismatch) or `ServiceError::Forbidden` (self-approval) while releasing both the database advisory lock and in-process mutex.
