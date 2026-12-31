# Proposal: PGOKF Service Layer (`pgokf-service`) and Versioned JSON API (`/api/v1/*`)

## Why

Today, `pgokf-web` mixes Askama server-rendered HTML presentation (`routes.rs`, templates, browser cookie sessions) directly with PGOKF's catalog application/business logic (search/browse/facets, bundle detail + sync/activity logs, concept provenance/links/history/packages, 3D/2D catalog graph assembly, 4-eyes human review workflow, document upload/check/edit/delete, workspace plugin build + lockfile freshness, status/stale/duplicate diagnostics, and admin bundle/token/registry/settings operations).

Meanwhile, `pgokf-mcp` intentionally exposes only 15 agent-facing MCP tools and omits human catalog administration, catalog-wide graph exploration, faceted/semantic/filter-only browse, provenance/review workflows, and diagnostics. As a result, external UIs or companion platforms (such as Tasker's unified CentraMem Knowledge UI) cannot consume PGOKF cleanly without either duplicating `pgokf-web`'s SQL/orchestration or settling for degraded MCP-only subsets.

Extracting a dedicated, UI-free **`pgokf-service`** Rust crate and exposing a complete versioned **`/api/v1/*` JSON Service API** on `pgokf-web` establishes a single DRY/SOLID business layer shared by both PGOKF's standalone Askama UI (visually and behaviorally unchanged) and first-class service clients.

## What Changes

- **New workspace crate `crates/pgokf-service`:**
  - Extracts UI-free domain, repository, and orchestration modules from `pgokf-web`: `db`, `store`, `type_groups`, `links`, `markdown`, `mcp_tokens`, `producer`, `url`, `identity` (`Role`, `Principal`, `valid_subject`), and a typed `CatalogService` + `ServiceError` covering all 12 catalog workflows.
  - Exposes `test-support` feature for `dead_db`, in-memory `McpTokenStore`, and mock producer test doubles.
  - Zero new external third-party dependencies.
- **Refactored `crates/pgokf-web` onto `pgokf-service`:**
  - Retains 100% of PGOKF's standalone Askama templates, static assets, CSS/JS, cookie sessions, Argon2/OIDC/GitHub authentication, and HTML/htmx routes unchanged for independent deployments.
  - Mounts a complete versioned **`/api/v1/*`** JSON Service API backed directly by `CatalogService` (overview, search/browse/facets, bundles, bundle detail + concepts + sync/activity logs + tree, concept detail + source + resource, catalog & neighborhood graph, plugins targets/preview/zip/freshness, review queue & 4-eyes decisions, document upload/check/edit/delete, status/stale/duplicates, and admin bundles/tokens/registry/settings/embeddings).
  - Adds opt-in **Service Bearer Token** authentication (`--service-token` / `OKF_WEB_SERVICE_TOKEN` + `--service-token-max-role` / `OKF_WEB_SERVICE_TOKEN_MAX_ROLE`) scoped strictly to `/api/v1/*`, with constant-time SHA-256 verification and validated `X-Pgokf-Actor` / `X-Pgokf-Role` operator delegation bounded by `max_role`.
  - Orders `same_origin_writes` strictly inside `authenticate` so CSRF protection is always enforced for cookie sessions and bypassed only after cryptographic verification of a service bearer token.

## Capabilities

### New Capabilities
- `service-layer/catalog-service`: Headless Rust `pgokf-service` library encapsulating PGOKF's catalog data layer and application workflows without Askama/Axum/cookie coupling.
- `service-layer/api-v1`: Complete versioned JSON REST Service API (`/api/v1/*`) with opt-in fail-closed Service Bearer Token auth and delegated actor identity.

### Modified Capabilities
- `pgokf-web`: Presentation handlers delegate to `pgokf-service` while preserving 100% standalone UI parity and all existing routes/tests.

## Impact

- **Affected crates:** `Cargo.toml` (workspace member), new `crates/pgokf-service`, `crates/pgokf-web`.
- **SQL API / DDL impact:** **None.** Zero schema or PostgreSQL extension DDL changes; uses existing `pgokf.*` 0.8.0 SQL API and `pgokf_web.*` tables unchanged.
- **Security & tenant boundary impact:** Preserves PostgreSQL `pgokf.tenant` row-level security and non-disclosure (`22023`). Service bearer token auth is opt-in (disabled / fail-closed by default), uses constant-time SHA-256 comparison (`aws-lc-rs`), rejects invalid `Authorization: Bearer` headers fail-closed on `/api/v1/*`, clamps `X-Pgokf-Role` to `max_role`, validates `X-Pgokf-Actor` via `valid_subject`, and enforces `Cache-Control: no-store` on one-time minted MCP tokens.
- **Out of scope:** Modifying PGOKF's standalone Askama HTML/CSS/JS look-and-feel, changing `crates/extension` SQL DDL, modifying `crates/pgokf-mcp`, or adding Python scripts.
