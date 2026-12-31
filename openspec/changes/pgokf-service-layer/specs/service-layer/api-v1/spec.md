## ADDED Requirements

### Requirement: Complete Versioned JSON Service API (`/api/v1/*`)
`pgokf-web` SHALL mount a versioned JSON REST API under `/api/v1/*` delegating directly to `CatalogService` and returning structured JSON envelopes (`{"error":{"status":<u16>,"message":"..."}}` on error, never HTML `303` login redirects).

#### Scenario: Read endpoints expose full PGOKF catalog parity
- **WHEN** an authenticated caller invokes `GET /api/v1/overview`, `GET /api/v1/search`, `GET /api/v1/bundles`, `GET /api/v1/bundles/{id}`, `GET /api/v1/bundles/{id}/tree`, `GET /api/v1/concepts/{bundle_id}/{*concept_id}`, `GET /api/v1/source/{bundle_id}/{*concept_id}`, `GET /api/v1/resource/{bundle_id}/{*concept_id}`, `GET /api/v1/graph`, `GET /api/v1/graph/{bundle_id}/{*concept_id}`, `GET /api/v1/plugins/targets`, `GET /api/v1/review`, `GET /api/v1/status`, `GET /api/v1/admin/bundles`, `GET /api/v1/admin/tokens`, `GET /api/v1/admin/registry`, `GET /api/v1/admin/registry/{id}`, or `GET /api/v1/admin/settings`
- **THEN** the server enforces the required `Role` and returns the complete structured JSON (or binary attachment for `/source` and `/resource`) with tenant non-disclosure preserved.

#### Scenario: Write and admin endpoints enforce role, writer availability, and `no-store` for minted tokens
- **WHEN** an authenticated caller invokes `POST /api/v1/plugins/preview`, `POST /api/v1/plugins/build.zip`, `POST /api/v1/plugins/freshness`, `POST /api/v1/review/{bundle_id}/{*concept_id}`, `POST /api/v1/documents/upload`, `POST /api/v1/documents/check`, `PUT /api/v1/documents/{bundle_id}/{*concept_id}`, `DELETE /api/v1/documents/{bundle_id}/{*concept_id}`, `POST /api/v1/admin/bundles`, `POST /api/v1/admin/tokens`, `DELETE /api/v1/admin/tokens/{id}`, `POST /api/v1/admin/registry`, `POST /api/v1/admin/registry/{id}`, or `POST /api/v1/admin/embeddings/sync`
- **THEN** the server returns `401` if unauthenticated, `403` if role is insufficient, `503` if no writer pool is configured, and attaches `Cache-Control: no-store` whenever a plaintext MCP token is minted.

### Requirement: Opt-In Fail-Closed Service Bearer Token Authentication
`pgokf-web` SHALL support optional `--service-token` / `OKF_WEB_SERVICE_TOKEN` (minimum 32 bytes) and `--service-token-max-role` / `OKF_WEB_SERVICE_TOKEN_MAX_ROLE` (default `admin`) scoped strictly to `/api/v1/*`.

#### Scenario: Unconfigured or invalid service bearer token fails closed
- **WHEN** a request to `/api/v1/*` carries an `Authorization: Bearer <token>` header while `OKF_WEB_SERVICE_TOKEN` is unset OR `<token>` does not match the stored SHA-256 digest in constant time
- **THEN** the server rejects the request with HTTP `401 Unauthorized` JSON and does NOT fall back to anonymous `Mode::None` or cookie sessions.

#### Scenario: Valid service bearer token delegates actor identity and clamps role
- **WHEN** a request to `/api/v1/*` carries a valid service bearer token with `X-Pgokf-Actor: alice` and `X-Pgokf-Role: admin` while `service_token_max_role` is `approver`
- **THEN** `Principal` resolves to `subject = "alice"`, `actor() = "human:alice"`, `role = Role::Approver`, and `same_origin_writes` permits server-to-server mutating requests.

#### Scenario: Invalid delegated actor or role headers fail closed
- **WHEN** a request with a valid service bearer token supplies an invalid `X-Pgokf-Actor` (violating `valid_subject`) or unknown `X-Pgokf-Role`
- **THEN** the server rejects the request with HTTP `400 Bad Request` JSON rather than silently attributing the request to a fallback actor or role.

#### Scenario: Cookie sessions always enforce same-origin CSRF on `/api/v1/*`
- **WHEN** a browser sends a cross-site `POST`, `PUT`, or `DELETE` to `/api/v1/*` authenticated by session cookie (without a valid service bearer token)
- **THEN** `same_origin_writes` rejects the request with HTTP `403 Forbidden` JSON.
