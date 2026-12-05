# OpenSpec + `pgokf` Integration

This pack connects [OpenSpec](https://openspec.dev) (spec-driven development in
Git) with a shared team `pgokf` catalog and `pgokf-mcp` server (for example on
Azure Container Apps with Microsoft Entra ID SSO).

## Architecture: Storage vs. MCP

OpenSpec and `pgokf` divide responsibilities cleanly rather than fighting over
the same files:

```text
  Developer + AI Agent (Git repo)
        │
        ├── 1. Queries shared org specs/ADRs/skills live ────────► pgokf-mcp (ACA, HTTPS + Bearer)
        │      (concept_search, traverse_concepts, get_skill,            │
        │       build_workspace_plugin, check_workspace_plugin_freshness) │
        │                                                                 ▼
        ├── 2. Authors openspec/changes/<chg>/ in Git PR          pgokf PostgreSQL Catalog
        │      (proposal.md, design.md, tasks.md, specs/)         (one indexed bundle per repo
        │                                                          + shared org skills bundle)
        └── 3. CI on merge runs pgokf-openspec-sync --apply ─────────────▲
               (projects openspec/ -> OKF bundle atomically)
```

- **Git + OpenSpec remains the authoring source of truth** for active changes
  (`proposal.md`, `design.md`, `tasks.md`, delta specs). Do not treat `pgokf`
  as a live write-back store for in-flight OpenSpec edits—Git gives atomic
  multi-file commits, diffs, branching, and PR reviews.
- **`pgokf` is the central indexed store** for published OpenSpec specs,
  proposals, designs, and archives across all team repositories—projected into
  OKF content bundles so every team can search and traverse cross-repo specs
  alongside Confluence pages, runbooks, and ADRs.
- **`pgokf-mcp` is the live MCP server** that every engineer's AI coding agent
  queries during OpenSpec workflows (`explore`, `propose`, `apply`, `archive`)
  and uses to synchronize team skills and workspace plugins.

---

## Contents

| Path | Purpose |
| --- | --- |
| [templates/config.yaml.example](templates/config.yaml.example) | Drop-in `openspec/config.yaml` wiring any repository's OpenSpec workflow into the shared `pgokf` MCP server. |
| [skills/openspec-pgokf-workflow/SKILL.md](skills/openspec-pgokf-workflow/SKILL.md) | Portable Agent Skills package you can ingest into your org `pgokf` bundle so every team agent follows the same OpenSpec + `pgokf-mcp` workflow. |
| [bin/pgokf-openspec-sync](bin/pgokf-openspec-sync) | Projects any repository's `openspec/` tree into valid OKF Markdown (dry-run `--output-dir` or atomic PostgreSQL commit `--apply` via `register_bundle_content_with_context`). |
| [bin/pgokf-openspec-check](bin/pgokf-openspec-check) | CI / pre-PR gate that validates `openspec/` (`openspec validate --all --strict`) and verifies `okf-workspace.lock` freshness against `pgokf-mcp` over HTTP. |
| [ci/github-actions-openspec-sync.yml.example](ci/github-actions-openspec-sync.yml.example) | Reusable GitHub Actions workflow template for PR validation and default-branch catalog sync. |

---

## Quick Start for Any Team Repository

1. **Initialize OpenSpec and copy the template config:**
   ```bash
   openspec init --tools none
   cp path/to/pgokf/integrations/openspec/templates/config.yaml.example openspec/config.yaml
   ```
   Edit `openspec/config.yaml` with your repository's domain constraints.

2. **Publish the shared workflow skill into your `pgokf` org bundle:**
   Include `integrations/openspec/skills/openspec-pgokf-workflow/` in your
   organization's skills bundle so developers pull it automatically when running
   `build_workspace_plugin` against your Azure Container Apps `pgokf-mcp`
   endpoint.

3. **Preview projecting your repo's `openspec/` directory into OKF Markdown:**
   ```bash
   integrations/openspec/bin/pgokf-openspec-sync \
     --openspec-dir ./openspec \
     --repo payments-api \
     --bundle openspec-payments-api \
     --output-dir /tmp/openspec-okf-preview
   ```

4. **Sync on merge into PostgreSQL (`pgokf_writer` role):**
   ```bash
   export OKF_PG_URL="postgresql://pgokf_writer:...@pg.internal:5432/pgokf?sslmode=verify-full"
   integrations/openspec/bin/pgokf-openspec-sync \
     --openspec-dir ./openspec \
     --repo payments-api \
     --bundle openspec-payments-api \
     --apply
   ```

5. **Check spec validity and workspace plugin drift in CI:**
   ```bash
   export PGOKF_MCP_URL="https://<mcp-fqdn>/mcp"
   export PGOKF_MCP_TOKEN="pgokf_..."
   integrations/openspec/bin/pgokf-openspec-check \
     --openspec-dir ./openspec \
     --lock-file ./okf-workspace.lock
   ```

## Projected OKF Concept Schema

| OpenSpec Path | OKF `type` | `status` | Internal Links Emitted |
| --- | --- | --- | --- |
| `openspec/specs/<cap>/spec.md` | `openspec-spec` | `stable` | Preserves original Markdown links |
| `openspec/changes/<chg>/proposal.md` | `openspec-proposal` | `draft` | Links to sibling `design.md`, `tasks.md`, and delta specs |
| `openspec/changes/<chg>/design.md` | `openspec-design` | `draft` | Links to sibling `proposal.md` and `tasks.md` |
| `openspec/changes/<chg>/tasks.md` | `openspec-tasks` | `draft` | Links to sibling `proposal.md` and `design.md` |
| `openspec/changes/<chg>/specs/<cap>/spec.md` | `openspec-delta` | `draft` | Links to canonical `/specs/<cap>/spec.md` and change `proposal.md` |
| `openspec/changes/archive/<date>-<chg>/*.md` | `openspec-archive` | `deprecated` | Included when `--include-archive` is passed |
