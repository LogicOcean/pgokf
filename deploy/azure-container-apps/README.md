# Deploying `pgokf` on Azure Container Apps with Microsoft Entra ID SSO

This pack runs the shared team catalog (`pgokf-web`, `pgokf-mcp`, and optionally
`pgokf-embed` and `pgokf-confluence`) on **Azure Container Apps (ACA)** with
**Microsoft Entra ID OIDC SSO**, so engineers sign in with corporate SSO while
their AI coding agents stay synchronized against one central `pgokf-mcp`
endpoint.

## Architecture

```text
  Team Browser (Entra ID SSO)            Team AI Agents (Claude / Codex / Cursor / Copilot / Gemini)
              │                                               │
              │ HTTPS (OIDC + Secure Cookie)                  │ HTTPS + Authorization: Bearer pgokf_...
              ▼                                               ▼
  ┌───────────────────────────┐                   ┌───────────────────────────┐
  │  ACA: pgokf-web (2..5x)   │                   │  ACA: pgokf-mcp (2..10x)  │
  │  Entra ID OIDC + UI + API │                   │  Pooled HTTP MCP + Cursor │
  │  GET /healthz (probe)     │                   │  GET /healthz (probe)     │
  └─────────────┬─────────────┘                   └─────────────┬─────────────┘
                │ TLS + TCP keepalive                           │ TLS + TCP keepalive
                └───────────────────────┬───────────────────────┘
                                        ▼
                      ┌───────────────────────────────────┐
                      │ Self-managed PostgreSQL + pgokf   │  ◄── ACA: pgokf-embed (Azure OpenAI)
                      │ (VM / AKS / private PG container) │  ◄── ACA Job: pgokf-confluence / pgokf-ingest
                      └───────────────────────────────────┘
```

### PostgreSQL Hosting Requirement

> **Important:** `pgokf` is a compiled native PostgreSQL extension (`pgokf.so`)
> built with `pgrx`. Managed PaaS offerings such as **Azure Database for
> PostgreSQL Flexible Server** do not allow uploading custom compiled
> extensions. Host PostgreSQL using the `pgokf` container image
> ([packaging/docker/README.md](../../packaging/docker/README.md)) on an Azure
> VM, AKS (`CloudNativePG` / StatefulSet), or private VNet host with TLS
> enabled, and mount its CA certificate into ACA if using a private CA
> (`OKF_PG_CA_CERT` or `sslrootcert=...` in the PostgreSQL URL).

---

## 1. Register the App in Microsoft Entra ID

1. In **Microsoft Entra admin center** → **App registrations** → **New registration**:
   - **Name**: `pgokf Catalog`
   - **Supported account types**: Single tenant (your organization)
   - **Redirect URI** (Web): `https://<web-fqdn>/auth/callback`
2. Under **Authentication**:
   - Set **Front-channel logout URL** (optional): `https://<web-fqdn>/`
3. Under **Certificates & secrets**:
   - Create a client secret and store its value in Azure Key Vault as
     `pgokf-entra-client-secret`.
4. Under **Token configuration**:
   - Click **Add groups claim** → select **Security groups** → enable **Group ID**
     for **ID tokens**.
   - Note the Object IDs of your Entra security groups for
     `OKF_WEB_AUTH_ROLE_MAP` (`<group-oid>=admin,<group-oid>=approver,...`).
5. Record:
   - **Directory (tenant) ID** → `<entra-tenant-id>`
   - **Application (client) ID** → `<entra-app-client-id>`
   - Issuer URL: `https://login.microsoftonline.com/<entra-tenant-id>/v2.0`

`pgokf-web` defaults `OKF_WEB_OIDC_SUBJECT_CLAIMS` to `sub` so catalog actors
(`human:<sub>`) remain immutable even if a user's email or UPN changes.

---

## 2. Provision Secrets in Azure Key Vault

Create the secrets referenced by the ACA manifests in `<vault-name>` and grant
your User-Assigned Managed Identity **Key Vault Secrets User** and **AcrPull**:

```bash
# Random 32-byte signing keys shared across replicas:
az keyvault secret set --vault-name <vault-name> --name pgokf-web-session-secret \
  --value "$(openssl rand -base64 32)"
az keyvault secret set --vault-name <vault-name> --name pgokf-mcp-cursor-key \
  --value "$(openssl rand -base64 32)"

# Entra ID client secret:
az keyvault secret set --vault-name <vault-name> --name pgokf-entra-client-secret \
  --value "<entra-client-secret>"

# Least-privilege PostgreSQL connection strings (TLS required):
az keyvault secret set --vault-name <vault-name> --name pgokf-reader-url \
  --value "postgresql://pgokf_web_reader:<pass>@<pg-host>:5432/pgokf?sslmode=verify-full"
az keyvault secret set --vault-name <vault-name> --name pgokf-writer-url \
  --value "postgresql://pgokf_web_writer:<pass>@<pg-host>:5432/pgokf?sslmode=verify-full"
```

---

## 3. Deploy the Container Apps

Copy the `.yaml.example` manifests outside the repository, fill in every
`<...>` placeholder (pinning your ACR image by `@sha256:...` digest), and
deploy:

```bash
az containerapp create -g <resource-group> -n pgokf-web   --yaml pgokf-web.yaml
az containerapp create -g <resource-group> -n pgokf-mcp   --yaml pgokf-mcp.yaml
# Optional: semantic/hybrid search worker using Azure OpenAI
az containerapp create -g <resource-group> -n pgokf-embed --yaml pgokf-embed.yaml
```

For scheduled Confluence Cloud or S3/Blob ingestion jobs, see
[deploy/confluence/azure-job.yaml.example](../confluence/azure-job.yaml.example).

---

## 4. Keep Team AI Agents in Sync

1. **Sign in to `pgokf-web` via Entra ID SSO** as a member of the mapped `admin`
   security group.
2. Open **Admin → MCP tokens** and mint a bearer token for each developer or
   automation pipeline:
   - `reader` — search concepts, traverse relationships, inspect skills, check
     workspace plugin freshness.
   - `builder` — everything in `reader`, plus `build_workspace_plugin`.
   - `writer` — everything in `builder`, plus `put_document` / `delete_document`
     into content bundles (all agent contributions arrive unverified until a
     different human approver reviews them in `pgokf-web`).
   - `admin` — bundle creation and lifecycle management.
3. Each developer sets their token once in their local shell/OS secret store:

   ```bash
   export PGOKF_MCP_TOKEN="pgokf_..."
   ```

4. Point every team harness at the shared ACA MCP endpoint
   `https://<mcp-fqdn>/mcp`:

   **Claude Code / Cursor / VS Code / Antigravity (`mcp.json`):**
   ```json
   {
     "mcpServers": {
       "pgokf": {
         "type": "http",
         "url": "https://<mcp-fqdn>/mcp",
         "headers": {
           "Authorization": "Bearer ${PGOKF_MCP_TOKEN}"
         }
       }
     }
   }
   ```

   **OpenAI Codex (`~/.codex/config.toml`):**
   ```toml
   [mcp_servers.pgokf]
   url = "https://<mcp-fqdn>/mcp"
   bearer_token_env_var = "PGOKF_MCP_TOKEN"
   ```

5. **Workspace plugin synchronization & drift detection:**
   - Generate a target-specific workspace pack from `pgokf-web` (**Plugins**) or
     via the `build_workspace_plugin` MCP tool with `mcp_url: "https://<mcp-fqdn>/mcp"`.
   - Commit the generated pack (including `okf-workspace.lock`) into your project
     repository — no tokens are ever written into generated files.
   - Agents and CI call `check_workspace_plugin_freshness` with the contents of
     `okf-workspace.lock`; when the shared catalog changes or a shipped concept
     is marked stale, `check_workspace_plugin_freshness` reports `stale` with
     the exact concept reasons so the workspace can be rebuilt.

6. **Pairing with OpenSpec (`integrations/openspec/`):**
   - See [integrations/openspec/README.md](../../integrations/openspec/README.md)
     for the complete OpenSpec integration pack: drop-in `openspec/config.yaml`
     template, portable `openspec-pgokf-workflow` Agent Skill,
     `pgokf-openspec-sync` (projects `openspec/` into a searchable `pgokf`
     content bundle on merge), and `pgokf-openspec-check` (CI gate combining
     `openspec validate --all --strict` with `check_workspace_plugin_freshness`
     against your ACA `pgokf-mcp` endpoint).
