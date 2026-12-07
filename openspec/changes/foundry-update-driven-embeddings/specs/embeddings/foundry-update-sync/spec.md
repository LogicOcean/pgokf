## ADDED Requirements

### Requirement: Azure Managed Identity Authentication for Embeddings Endpoints
The embeddings client MUST support native Azure Managed Identity (Entra ID) authentication for Microsoft Foundry and Azure OpenAI endpoints without requiring static API keys.

#### Scenario: Acquiring and caching a bearer token in Azure Container Apps
- **WHEN** `OKF_EMBED_AUTH=azure-managed-identity` is configured with `OKF_EMBED_AZURE_CLIENT_ID` in an Azure Container Apps environment where `IDENTITY_ENDPOINT` and `IDENTITY_HEADER` are present
- **THEN** the client requests a bearer token for resource `https://cognitiveservices.azure.com` with the `X-IDENTITY-HEADER` header and `client_id` query parameter, caches it in memory until 2 minutes before expiry, and sends `Authorization: Bearer <token>` (never `api-key`) to the embeddings endpoint

#### Scenario: Automatic single refresh on HTTP 401
- **WHEN** the embeddings endpoint responds with HTTP `401 Unauthorized` while using a cached Managed Identity token
- **THEN** the client clears the cached token, mints one fresh token, and retries the request once without logging the token or identity header

#### Scenario: Conflicting authentication settings fail closed at startup
- **WHEN** both `OKF_EMBED_API_KEY` and `OKF_EMBED_AZURE_CLIENT_ID` (or `OKF_EMBED_AUTH=azure-managed-identity` with `OKF_EMBED_API_KEY`) are supplied
- **THEN** configuration validation refuses startup with an explicit error

### Requirement: Matryoshka Dimension Alignment Across Embedder and Web Search
Both `pgokf-embed` and `pgokf-web` MUST accept an optional Matryoshka `dimensions` override (`OKF_EMBED_DIMENSIONS`) and send it in every embedding request body so models like `text-embedding-3-large` produce vectors matching `pgokf`'s `embedding_dim` policy.

#### Scenario: Query embedding matches truncated HNSW catalog dimension
- **WHEN** `pgokf-web` is configured with `OKF_EMBED_MODEL=text-embedding-3-large` and `OKF_EMBED_DIMENSIONS=1536` against a catalog whose `embedding_dim` is `1536`
- **THEN** startup dimension verification and every semantic or hybrid search request includes `"dimensions": 1536` in the JSON payload and passes dimension alignment

#### Scenario: Zero or mismatched dimensions fail closed
- **WHEN** `OKF_EMBED_DIMENSIONS=0` is configured, or `OKF_EMBED_DIMENSIONS` disagrees with the catalog's `embedding_dim`
- **THEN** startup or reconciliation refuses to proceed so no paid API re-embedding loop occurs

### Requirement: Full Catalog Update Notifications Including Removals
When the durable `notify_channel` configuration key is non-empty, `pgokf` MUST emit transactional `pg_notify` announcements on bundle syncs (adds, edits, document removals) AND on bundle lifecycle changes (`unregister_bundle`, `set_bundle_enabled`, `retire_bundle`, `unretire_bundle`).

#### Scenario: Document deletion cascades embeddings and emits update notification
- **WHEN** a document is deleted from a content or filesystem bundle while `notify_channel` is set
- **THEN** PostgreSQL deletes its `pgokf.concept_embedding` row in the same transaction via `ON DELETE CASCADE` and emits a `pg_notify` payload with `removed >= 1` upon commit

#### Scenario: Bundle lifecycle mutations emit update notifications
- **WHEN** an operator unregisters, disables, enables, retires, or unretires a bundle while `notify_channel` is set
- **THEN** `pgokf` emits a transactional `pg_notify` payload naming `bundle_id`, `op`, and `event_id` on `notify_channel`, and emits nothing when `notify_channel` is empty

### Requirement: Event-Driven and On-Demand Embedding Reconciliation
Both `pgokf-embed` (`--listen <channel>`) and `pgokf-web` (`--embed-listen-channel <channel>`) MUST support passive PostgreSQL `LISTEN`/`NOTIFY` reconciliation with zero polling cadence, plus explicit on-demand reconciliation.

#### Scenario: Idle catalog incurs zero polling and zero inference calls
- **WHEN** the listener is running and no catalog updates commit
- **THEN** the worker remains passively blocked on PostgreSQL `LISTEN <channel>` without issuing periodic queries or calling the embeddings endpoint

#### Scenario: Catalog additions, edits, and removals reconcile automatically
- **WHEN** a catalog update commits and fires `pg_notify` on the configured channel
- **THEN** the listener coalesces rapid bursts over a 500ms debounce window and runs one incremental pass that embeds only missing or invalidated active concepts (performing zero inference calls when only removals occurred)

#### Scenario: On-demand reconciliation from Admin Settings
- **WHEN** an authenticated `admin` submits `POST /admin/embeddings/sync` with valid same-origin headers while update-driven sync is enabled
- **THEN** `pgokf-web` triggers an immediate reconciliation pass and redirects to `/admin/settings` with a confirmation notice, while non-admins and cross-origin requests are refused

#### Scenario: Invalid listen channel identifiers fail closed
- **WHEN** an unsafe or overlong channel name (not matching `[A-Za-z_][A-Za-z0-9_]{0,62}`) is supplied to `--listen` or `--embed-listen-channel`
- **THEN** startup validation refuses the channel before connecting to PostgreSQL
