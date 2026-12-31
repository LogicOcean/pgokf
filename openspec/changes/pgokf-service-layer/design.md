# Design: PGOKF Service Layer (`pgokf-service`) and Versioned JSON API (`/api/v1/*`)

## Context

`pgokf-web` currently holds 4,081 lines of typed SQL data access (`db.rs`), 893 lines of code-registry producer client (`producer.rs`), 485 lines of MCP token management (`mcp_tokens.rs`), 412 lines of document store confinement (`store.rs`), plus ~4,000 lines of non-HTML application orchestration embedded inside `routes.rs` (12,656 lines). `pgokf-verifier` pins `crates/pgokf-web/src/{user_store.rs, session_store.rs, main.rs}` and audits static parameterized SQL across the workspace.

## Goals / Non-Goals

### Goals
- Extract a clean, UI-free `crates/pgokf-service` crate (`edition = "2024"`, `rust-version = "1.96"`, `#![forbid(unsafe_code)]`, `clippy::pedantic -D warnings`, zero new external dependencies).
- Expose a complete `/api/v1/*` JSON REST API covering every PGOKF catalog, graph, review, authoring, plugin, status, and admin workflow.
- Support both existing browser sessions (cookie/OIDC/header, CSRF-enforced) and opt-in Service Bearer Token auth (`OKF_WEB_SERVICE_TOKEN`, fail-closed when unset) with delegated `X-Pgokf-Actor` / `X-Pgokf-Role` for trusted upstream portals (e.g., CentraMem / Tasker SSO) so 4-eyes review separation operates on real human identities (`human:<actor>`).
- Keep standalone `pgokf-web` Askama HTML/CSS/JS UI 100% visually and behaviorally unchanged.

### Non-Goals
- No changes to `crates/extension` or SQL migrations.
- No changes to `pgokf-web` Askama templates or static CSS/JS assets.
- No `user_store.rs`, `session_store.rs`, or `oidc.rs` extraction (browser-auth concerns remain in `pgokf-web`, also preserving `pgokf-verifier` pins).

## Decisions

### 1. Crate Boundary & Zero-Duplication Ownership
- **Decision:** Move `db`, `store`, `type_groups`, `links`, `markdown`, `mcp_tokens`, `producer`, `url` (pure percent-encoding), and `identity` (`Role`, `Principal`, `valid_subject`) into `crates/pgokf-service`, topped by `CatalogService` and typed `ServiceError` (`BadRequest`, `Unauthorized`, `Forbidden`, `NotFound`, `Conflict`, `Unavailable`, `BadGateway`, `Internal`).
- **Rationale:** Strictly separates domain/application orchestration from HTTP/HTML presentation. `pgokf-web` imports `pgokf-service` for both Askama pages and `/api/v1/*` JSON routes, guaranteeing identical validation, lock ordering, and 4-eyes review rules across both surfaces.
- **Alternative rejected:** Adding ad-hoc JSON handlers directly inside `routes.rs` without extracting `pgokf-service` would deepen the 12.6k-line monolith and block future Rust service reuse.

### 2. Lock Ordering, Transaction Boundaries & Concurrency Control
- **Content bundle write/review lock ordering:** Always acquire in-process `CatalogService::rebuilds` (`tokio::sync::Mutex`) **before** acquiring the PostgreSQL advisory lock (`writer.lock_content_bundle(name)`), and always call `lock.release().await` before dropping the mutex guard. Every overwrite check (`forbid_overwrite` for `Role::Uploader`) and optimistic hash check (`expected_hash` for 4-eyes review) executes strictly **inside** the lock.
- **Plugin build concurrency:** Bounded by `CatalogService::builds` (`tokio::sync::Semaphore`, `MAX_PLUGIN_BUILDS = 2`) with non-blocking `try_acquire()` returning `503 Service Unavailable` when saturated so plugin builds cannot starve the reader pool.
- **Request timeout & in-flight cap:** Preserves `MAX_IN_FLIGHT = 64` and `REQUEST_TIMEOUT = 30s` across both HTML and `/api/v1/*` routes; `/healthz` remains outside auth and concurrency limits.

### 3. Middleware Ordering & Fail-Closed Service Bearer Auth
- **Decision:** Order Axum layers (outermost -> innermost): `security_headers` -> `shape_errors` -> `request_timeout` -> `ConcurrencyLimitLayer` -> `authenticate` -> `same_origin_writes` -> router.
- **Rationale:** Moving `same_origin_writes` inside `authenticate` ensures CSRF is skipped **only** when `Session.via_service_token == true` (set exclusively after constant-time `aws_lc_rs::constant_time::verify_slices_are_equal` SHA-256 verification on `/api/v1/*`), while cookie/OIDC sessions ALWAYS enforce same-origin CSRF and receive proper JSON `403` error envelopes on `/api/*`.
- **Fail-closed rules:**
  - `OKF_WEB_SERVICE_TOKEN` unset/empty -> `ServiceTokenAuth` is `None`; any `Authorization: Bearer` on `/api/v1/*` is rejected with JSON `401`.
  - Token shorter than 32 bytes -> rejected at startup validation (`Cli::validate()`).
  - Non-matching Bearer token on `/api/v1/*` -> JSON `401` (never falls back to `Mode::None` anonymous or cookie identity).
  - Service Bearer Token presented on non-`/api/v1/*` routes (HTML pages, `/admin/people`, `/login`) -> ignored/rejected (strictly scoped to `/api/v1/*`).
  - `X-Pgokf-Actor` invalid per `valid_subject()` -> JSON `400` fail-closed.
  - `X-Pgokf-Role` unrecognized -> JSON `400` fail-closed; valid role is clamped to `requested.min(max_role)`.
  - API auth guards (`require_api_role` / `require_api_writer`) ALWAYS return JSON `401`/`403`/`503`, never `303 See Other` login redirects.

### 4. Multi-Replica / Azure Container Apps Behavior
- `pgokf-service` holds no durable local session state; all catalog/review/token/bundle state is persisted in PostgreSQL with advisory locks for cross-replica write serialization.
- `ServiceTokenAuth` compares stateless SHA-256 digests derived from the shared `OKF_WEB_SERVICE_TOKEN` secret across replicas.
- `/healthz` remains unauthenticated and outside concurrency limits for load-balancer probes.

## Risks / Trade-offs
- **Large refactor surface in `pgokf-web`:** Mitigated by keeping clean re-exports inside `pgokf-web`, preserving all 251 existing `pgokf-web` tests (68 moved to `pgokf-service` + 183 kept in `pgokf-web`), and gating `dead_db` / `mock_producer` / `McpTokenStore::memory` behind `pgokf-service`'s `test-support` feature.
- **`pgokf-verifier` static checks:** Mitigated by keeping `user_store.rs`, `session_store.rs`, and `main.rs` in `crates/pgokf-web/src/`, keeping all SQL static/parameterized, adding zero new dependencies, and running the full `pgokf-verifier` suite.
