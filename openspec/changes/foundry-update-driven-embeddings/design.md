# Design

## Context

See `proposal.md` for motivation. `pgokf` keeps PostgreSQL completely offline: `crates/extension` stores embeddings in `pgokf.concept_embedding`, cascades removals via `ON DELETE CASCADE`, invalidates edited concepts inside `run_bundle_sync`, and filters retired/disabled bundles out of semantic and hybrid search. All HTTP calls to embeddings services live in `pgokf-companion`, consumed by `pgokf-embed` and `pgokf-web`.

## Goals / Non-Goals

**Goals:**
- Keyless authentication to private Microsoft Foundry (`AIServices`, `disableLocalAuth = true`) from Azure Container Apps using a dedicated User-Assigned Managed Identity (`Cognitive Services OpenAI User`).
- Exact Matryoshka dimension alignment (`1536` dims on `text-embedding-3-large`) across both bulk/update embedding and `pgokf-web` query embedding.
- Zero-cadence, event-driven reconciliation reacting to every catalog update (adds, edits, document deletions, bundle removals, and bundle state changes) with zero extra always-on container cost when hosted inside `pgokf-web`, plus on-demand triggers (Web Admin UI + one-shot `pgokf-embed` Manual ACA Job).
- Zero SQL/DDL schema changes and zero new external crate dependencies.

**Non-Goals:**
- Polling loops or scheduled embedding timers (`--watch` remains supported for legacy Compose users, never used in Azure).
- Performing network I/O from inside PostgreSQL.
- Replacing the downstream Azure deployment's existing OIDC SSO registration.

## Decisions

1. **Keyless Managed Identity in `EmbeddingsClient` (rather than Key Vault API keys):**
   - *Rationale:* National Grid's Cognitive Services landing zone enforces `disableLocalAuth = true`. Calling ACA's `IDENTITY_ENDPOINT` (`X-IDENTITY-HEADER`, `api-version=2019-08-01`, `resource=https://cognitiveservices.azure.com`, optional `client_id`) with IMDS fallback (`169.254.169.254`) eliminates static keys and enables assigning a dedicated narrow UAMI (`pgokf-dev-eus2-embed-id-01`) with `lifecycle = "Main"` while keeping the ACR/Key Vault UAMI (`pgokf-dev-eus2-id-01`) at `lifecycle = "None"`.
   - *Alternative considered:* Azure SDK crates (`azure_identity`). Rejected to avoid heavy transitive dependencies, notice/license churn, and `cargo deny` impact when the MSI HTTP contract is a single GET returning JSON.

2. **PostgreSQL `LISTEN`/`NOTIFY` with static parameterized SQL in `pgokf-pgconn::listen`:**
   - *Rationale:* `pgokf-verifier`'s `positional.rs` static SQL analyzer audits all SQL strings passed to `tokio-postgres` execution methods. Passing the channel name through `set_config('pgokf.listen_channel', $1, false)` followed by a static `DO $$ BEGIN EXECUTE pg_catalog.format('LISTEN %I', pg_catalog.current_setting('pgokf.listen_channel')); END $$;` eliminates dynamic SQL string formatting in Rust, uses PostgreSQL's own `%I` identifier quoting on top of Rust identifier validation, and works under the non-superuser `pgokf_writer` role.
   - *Alternative considered:* Rust `format!("LISTEN {channel}")`. Rejected because it violates `positional.rs` static SQL verification.

3. **Shared `pgokf_companion::embed_sync` module driven by `pgokf-web` + `pgokf-embed`:**
   - *Rationale:* `pgokf-web` already runs continuously (`minReplicas = 1`) with `OKF_PG_WRITER_URL` and `EmbeddingsClient`. Hosting the passive `LISTEN` loop inside `pgokf-web` (opt-in via `OKF_EMBED_LISTEN_CHANNEL`) provides instant update-driven vectorization for Web UI, MCP, CLI, and SQL mutations at $0 additional idle container cost, while `pgokf-embed` reuses the exact same reconciler for one-shot Manual ACA Jobs or standalone `--listen` deployments.
   - *Ordering & transaction boundaries:* `LISTEN <channel>` is registered *before* the initial/reconnect catch-up pass so updates committing during catch-up queue in PostgreSQL and are never missed. Each pass opens a short-lived writer connection with `statement_timeout = '60s'` and `lock_timeout = '15s'`, reads `pgokf.get_config()`, validates alignment, and writes via `pgokf.set_concept_embedding_cas` (which locks each concept row `FOR UPDATE` and compares `file_hash`, cleanly skipping concurrent edits/removals).
   - *Multi-replica ACA note:* If `pgokf-web` scales past `minReplicas = 1`, each replica would receive the `pg_notify` broadcast and could race on the same pending batch (safe due to `set_concept_embedding_cas`, but redundant API tokens). For multi-replica `pgokf-web` deployments, disable `OKF_EMBED_LISTEN_CHANNEL` on `pgokf-web` and run a single-replica `pgokf-embed --listen` or `Manual` job; in `US-248361`, `web` runs at `minReplicas = 1, maxReplicas = 1`, avoiding duplicate calls.

4. **Extending `notify_channel` to bundle lifecycle mutations (`admin.rs`):**
   - *Rationale:* Syncs already emit `pg_notify` in `sync.rs`, covering document adds, edits, and deletions. Adding `emit_lifecycle_notification` to `unregister_bundle`, `set_bundle_enabled`, `retire_bundle`, and `unretire_bundle` ensures re-enabling or unretiring a bundle wakes the reconciler immediately and unregistering/retiring announces cleanly inside the same transaction (holding the per-bundle advisory lock).

## Risks / Trade-offs

- **PostgreSQL restarts drop `LISTEN` connections** -> `run_listen_loop` detects EOF on the notification receiver, reconnects with exponential backoff (`2s..30s`), re-subscribes `LISTEN` *before* running a catch-up pass, and relies on `pgokf-pgconn`'s 30s TCP keepalives to prevent Azure Load Balancer 4-minute idle drops.
- **Multi-replica `pgokf-web` with `OKF_EMBED_LISTEN_CHANNEL` enabled** -> Documented as single-replica listener; `set_concept_embedding_cas` prevents corruption if scaled, and operators can move `--listen` to a dedicated 1-replica `pgokf-embed` service if `pgokf-web` scales horizontally.
- **Existing initialized databases ignore `PGOKF_POLICY` env changes** -> Document explicit one-time `ALTER EXTENSION pgokf UPDATE`, `pgokf.set_config(...)`, and `pgokf.rebuild_embedding_index()` commands for live upgrades.
