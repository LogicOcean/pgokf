## 1. PostgreSQL Listener & Extension Notifications

- [x] 1.1 Add `validate_listen_channel`, static parameterized `listen`, and `connect_listener` to `crates/pgokf-pgconn/src/lib.rs` with unit tests.
- [x] 1.2 Add `config::notify_channel()` helper in `crates/extension/src/catalog/config.rs` and emit transactional `pg_notify` announcements from `unregister_bundle`, `set_bundle_enabled`, `retire_bundle`, `unretire_bundle`, and `purge_retired` in `crates/extension/src/catalog/admin.rs`.

## 2. Foundry Auth & Shared Update-Driven Reconciler

- [x] 2.1 Add `EmbedAuth` (including native Azure Managed Identity via ACA `IDENTITY_ENDPOINT` / `IDENTITY_HEADER` and IMDS fallback, token caching, proactive refresh, and 401 retry) and `.cognitiveservices.azure.com` / `.services.ai.azure.com` detection to `crates/pgokf-companion/src/embeddings.rs` with mock-server unit tests.
- [x] 2.2 Add shared `crates/pgokf-companion/src/embed_sync.rs` (feature `embeddings-sync`) implementing policy alignment, keyset-paged resilient batch embedding, `run_pass`, and zero-cadence `run_listen_loop` with 500ms burst debouncing and on-demand `Notify` trigger.
- [x] 2.3 Update `crates/pgokf-embed` to delegate to `pgokf_companion::embed_sync` and expose `--auth`, `--azure-client-id`, and `--listen`.
- [x] 2.4 Update `crates/pgokf-web` to expose `--embed-auth`, `--embed-azure-client-id`, `--embed-dimensions`, `--embed-listen-channel`, background `LISTEN` lifecycle tied to graceful shutdown, and Admin on-demand sync (`POST /admin/embeddings/sync`).

## 3. Security Advisories, Fixtures & Deployment Templates

- [x] 3.1 Upgrade `serde_json` to `1.0.157` (`RUSTSEC-2026-0649`, `RUSTSEC-2026-0650`) and verify `cargo deny check`.
- [x] 3.2 Refresh the 4 `tests/mcp-golden/*build_workspace_plugin.json` and 5 `*check_workspace_plugin_freshness.json` fixtures for `0.8.0`'s hardened `okf.sh`.
- [x] 3.3 Update `deploy/azure-container-apps/` examples and companion READMEs for Microsoft Foundry Managed Identity and update-driven sync.

## 4. Verification Gates

- [x] 4.1 Run `openspec validate --all --strict`.
- [x] 4.2 Run `cargo test --workspace --exclude pgokf`, `cargo clippy` (`-D warnings` including `pg18` extension), `cargo deny check`, and `pgokf-verifier` (`mcp-golden`, `source-guard`, `positional-check`, `notices`).
- [x] 4.3 Run live PostgreSQL 18 end-to-end verification of `LISTEN`/`NOTIFY` reconciliation across add, edit, delete, and bundle lifecycle mutations.
- [x] 4.4 Run `qualia --allow-skipped --no-cache` and independent adversarial review across both `pgokf` and `US-248361` diffs.
