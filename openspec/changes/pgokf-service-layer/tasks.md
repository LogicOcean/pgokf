# Tasks: PGOKF Service Layer (`pgokf-service`) & `/api/v1/*` JSON API

## 1. Extract `crates/pgokf-service`
- [x] 1.1 Add `crates/pgokf-service` to root `Cargo.toml` workspace members (zero new external dependencies, `edition = "2024"`, `rust-version = "1.96"`, `[lints] workspace = true`).
- [x] 1.2 Move `db.rs`, `store.rs`, `type_groups.rs`, `links.rs`, `markdown.rs`, `mcp_tokens.rs`, `producer.rs`, `url.rs` (pure percent-encoding), and `identity.rs` (`Role`, `Principal`, `valid_subject`) into `crates/pgokf-service/src/` with `test-support` feature gating `dead_db`, `McpTokenStore::memory`, and `mock_producer`.
- [x] 1.3 Implement `CatalogService` and typed `ServiceError` in `crates/pgokf-service/src/service/` covering all 12 domain areas (overview, search/browse/facets, bundles + bundle detail + sync/activity logs + tree, concept detail + source + resource, catalog & seeded graph JSON, plugins targets/preview/zip/freshness, 4-eyes review, document upload/check/edit/delete, status/stale/duplicates, admin bundles + `pg_cron` cadence, admin MCP tokens, admin code registry, admin settings + embedding sync).

## 2. Refactor `crates/pgokf-web` & Mount `/api/v1/*` JSON API
- [x] 2.1 Refactor `crates/pgokf-web` to depend on `pgokf-service`, keeping all Askama templates, static assets, HTML/htmx routes, `user_store.rs`, `session_store.rs`, `oidc.rs`, and `main.rs` visually and behaviorally unchanged.
- [x] 2.2 Implement `ServiceTokenAuth` (`--service-token` / `OKF_WEB_SERVICE_TOKEN` >= 32 bytes, `--service-token-max-role` / `OKF_WEB_SERVICE_TOKEN_MAX_ROLE`), constant-time SHA-256 verification via `aws-lc-rs`, validated `X-Pgokf-Actor` / `X-Pgokf-Role` delegation, and `authenticate` -> `same_origin_writes` middleware ordering.
- [x] 2.3 Implement dedicated `crates/pgokf-web/src/api_v1.rs` mounting all `/api/v1/*` endpoints with JSON-only auth guards (`401`/`403`/`503`, never `303`) and `Cache-Control: no-store` on minted MCP tokens.

## 3. Verification & Quality Gates
- [x] 3.1 Add comprehensive unit and route tests covering `pgokf-service`, every `/api/v1/*` endpoint, fail-closed `ServiceTokenAuth`, role clamping, invalid actor/role rejection, cookie CSRF enforcement, and 4-eyes review.
- [x] 3.2 Run `openspec validate --all --strict`.
- [x] 3.3 Run `cargo fmt --all -- --check`, `cargo test -p pgokf-service -p pgokf-web --locked`, `cargo clippy --workspace --all-targets --no-default-features --features pg18 --locked -- -D warnings`, `cargo deny check`, and `pgokf-verifier` (`positional-check`, `compose-check`, `source-guard`, `workflow-check`).
- [ ] 3.4 Run Qualia 2.9+ and independent Stage 11 Adversarial Review on the full `pgokf` change.
