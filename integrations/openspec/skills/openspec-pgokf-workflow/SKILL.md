---
name: openspec-pgokf-workflow
description: Use the shared pgokf MCP catalog alongside OpenSpec (explore, propose, apply, archive) so team agents stay synchronized on canonical org specs, ADRs, and skills.
license: AGPL-3.0-only
tags:
  - openspec
  - pgokf
  - workflow
  - spec-driven
---

# OpenSpec + pgokf Team Workflow

Follow this procedure whenever planning, implementing, or archiving a change in
a repository that uses OpenSpec alongside a shared `pgokf` MCP server.

## 1. Check Workspace Freshness First

If the repository contains an `okf-workspace.lock` file:

1. Call the `check_workspace_plugin_freshness` MCP tool with the contents of
   `okf-workspace.lock`.
2. If the status is `stale` or `retired`, inspect the returned reasons and
   rebuild the workspace pack (`build_workspace_plugin`) or query the live
   catalog directly before making architectural decisions.

## 2. Explore & Propose (`openspec-explore` / `openspec-propose`)

Before creating or editing `openspec/changes/<change>/proposal.md`:

1. Search the shared catalog with `concept_search`:
   - Check existing canonical specs (`type: "openspec-spec"`), active cross-team
     proposals (`type: "openspec-proposal"`), ADRs, services, and runbooks.
   - Prefer `human-reviewed` concepts when documents disagree.
2. Walk related concepts with `traverse_concepts` or `concept_neighbors` to find
   downstream services, runbooks, or delta specs that touch the same capability.
3. Cite relevant catalog concepts by canonical identity `(bundle_id:concept_id)`
   in `proposal.md` and `design.md`.

## 3. Apply (`openspec-apply-change`)

1. Keep all OpenSpec authoring in Git (`openspec/changes/<change>/`); do not
   write in-flight OpenSpec drafts back to `pgokf` with `put_document`.
2. Follow all constraints in `openspec/config.yaml` and verify tasks with real
   tests before checking them off in `tasks.md`.

## 4. Validate & Archive (`openspec-archive-change`)

1. Run `openspec validate --all --strict` and resolve every error or warning.
2. Archive the change in Git (`openspec archive <change>`).
3. Once merged to the default branch, CI runs `pgokf-openspec-sync --apply` so
   every teammate's agent immediately sees the updated canonical specs over
   `pgokf-mcp`.
