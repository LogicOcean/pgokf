# Proposal

## Why

Enterprise Azure deployments of `pgokf` (such as Azure Container Apps behind private endpoints) enforce `disableLocalAuth = true` on Microsoft Foundry (`AIServices`) accounts and prefer event-driven, pay-per-token vectorization over always-on polling workers. Previously, `pgokf-web` lacked Matryoshka `--embed-dimensions` support (breaking `text-embedding-3-large` truncated to 1536 dims to fit `pgvector`'s 2000-dimension HNSW cap), neither `pgokf-web` nor `pgokf-embed` supported native Azure Managed Identity authentication, bundle lifecycle operations (`unregister_bundle`, `set_bundle_enabled`, `retire_bundle`, `unretire_bundle`) did not emit `notify_channel` notifications, and embeddings only updated via polling (`--watch`) or manual runs.

## What Changes

- Add native Azure Managed Identity (`EmbedAuth::AzureManagedIdentity`) support to `pgokf-companion::embeddings::EmbeddingsClient` (supporting Azure Container Apps `IDENTITY_ENDPOINT` / `IDENTITY_HEADER` and IMDS fallback, token caching with proactive refresh, single 401 refresh-and-retry, and `.cognitiveservices.azure.com` / `.services.ai.azure.com` URL support).
- Add PostgreSQL `LISTEN`/`NOTIFY` helper (`connect_listener`, `validate_listen_channel`, static parameterized `listen`) to `pgokf-pgconn`.
- Extract shared embedding reconciliation and event-driven `LISTEN`/`NOTIFY` update loop (`pgokf_companion::embed_sync`) with zero polling cadence, 500ms burst debouncing, startup/reconnect catch-up, and explicit on-demand trigger support.
- Wire `--auth` (`OKF_EMBED_AUTH`), `--azure-client-id` (`OKF_EMBED_AZURE_CLIENT_ID`), and `--listen` (`OKF_EMBED_LISTEN_CHANNEL`) into `pgokf-embed`.
- Wire `--embed-auth`, `--embed-azure-client-id`, `--embed-dimensions` (`OKF_EMBED_DIMENSIONS`), `--embed-listen-channel`, and **Admin -> Settings -> Sync embeddings now** (`POST /admin/embeddings/sync`) into `pgokf-web`.
- Emit transactional `pg_notify` announcements on `notify_channel` from bundle lifecycle operations (`unregister_bundle`, `set_bundle_enabled`, `retire_bundle`, `unretire_bundle`) in `crates/extension/src/catalog/admin.rs` so update listeners observe every catalog mutation (additions, edits, document removals, bundle removals, and state transitions).
- Update `serde_json` from `1.0.151` to `1.0.157` (`RUSTSEC-2026-0649`, `RUSTSEC-2026-0650`) and refresh the 4 frozen `tests/mcp-golden/*build_workspace_plugin.json` fixtures for `0.8.0`'s hardened `okf.sh`.
- Update `deploy/azure-container-apps/` example manifests for Microsoft Foundry Managed Identity and update-driven `OKF_EMBED_LISTEN_CHANNEL`.

## Capabilities

### New Capabilities
- `embeddings/foundry-update-sync`: Keyless Microsoft Foundry / Azure OpenAI Managed Identity authentication, Matryoshka dimension alignment across `pgokf-web` and `pgokf-embed`, full catalog-update `notify_channel` emissions (including removals and lifecycle transitions), and zero-cadence `LISTEN`/`NOTIFY` + on-demand embedding reconciliation.

### Modified Capabilities
<!-- None: no existing capability specs under openspec/specs/ yet. -->

## Impact

- **Affected crates:** `crates/extension` (`catalog/config.rs`, `catalog/admin.rs`), `crates/pgokf-pgconn`, `crates/pgokf-companion`, `crates/pgokf-embed`, `crates/pgokf-web`.
- **SQL API / DDL impact:** None. All changes in `crates/extension` are internal Rust logic inside existing `#[pg_extern]` functions; no tables, columns, signatures, or migration files change.
- **Security & tenant boundary impact:** Preserves `pgokf.tenant` RLS, `pgokf_writer` / `pgokf_reader` role boundaries, `#![forbid(unsafe_code)]`, static SQL verification (`positional.rs`), CSRF `same_origin_writes` + `Role::Admin` gating on `POST /admin/embeddings/sync`, and redaction of Managed Identity tokens and headers. Enables zero-API-key Foundry access using a dedicated narrow Managed Identity (`Cognitive Services OpenAI User`).
- **Out of scope:** Changing the borrowed OIDC SSO provider configuration in downstream Azure IaC, adding a semantic search MCP tool signature change, or altering `pgokf`'s offline-database boundary (PostgreSQL still never performs network I/O).
