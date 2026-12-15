---
name: project-memory
description: >-
  Query, consolidate, and maintain shared personal project memory via the
  personal-memory MCP server across Antigravity (Neon), Claude Code, and Codex.
  Use for deep SQL lookups, cross-project recall, session transcript drill-down,
  and note consolidation/supersession.
---

# Personal Project Memory Runbook

## Canonical `project_id` Derivation (Zero Per-Repo Config)
Derive `project_id` from `git remote get-url origin` so worktrees, renamed checkouts, and cloud sandboxes always resolve to the same slug:
```sh
git remote get-url origin \
  | sed -E 's#/*$##; s#\.git$##; s#^[a-zA-Z0-9+.-]+://[^/]+/##; s#^[^:]+:##' \
  | tr '[:upper:]' '[:lower:]' \
  | sed -E 's#/#--#g; s#[^a-z0-9_-]+#-#g'
```
Example: `git@github.com:owner/my-repo.git` → `owner--my-repo`. Fall back to folder basename if outside Git, or `global` when no workspace is open.

## Core Tools (`personal-memory` MCP)
- `memory_query`: Read-only DuckDB SQL over `events`, `notes`, and `active_notes`.
- `memory_search`: Lexical / BM25 search (`group_by_session: true` returns ranked sessions with `source_session_id` provenance).
- `memory_read_session`: Verbatim ordered turns for a `session_id` or `source_session_id`.
- `memory_save_note`: Durable curated note (`project_id`, `topic`, `summary`, optional `supersedes_id`, `source_event_ids`, `agent`).
- `memory_save_event` / `memory_save_events_batch`: Immutable append-only raw event records.

## Standard SQL Patterns

### 1. Load Project Brief (`active_notes`)
```sql
SELECT note_id, project_id, topic, summary, agent, ts
FROM active_notes
WHERE project_id IN ('<owner--repo>', 'global')
ORDER BY ts DESC
LIMIT 25
```

### 2. Cross-Project Topic Index (Finds Multi-Repo & Umbrella Notes)
```sql
SELECT project_id, topic, note_id, agent, ts
FROM active_notes
ORDER BY ts DESC
LIMIT 100
```

### 3. Inspect Cross-Agent Handoffs (Neon / Claude / Codex)
```sql
SELECT ts, agent, authenticated_as, topic, summary
FROM active_notes
WHERE project_id = '<project_id>'
ORDER BY ts DESC
LIMIT 15
```

### 4. Find Prior Decisions Across All Projects
```sql
SELECT project_id, topic, agent, ts, summary
FROM active_notes
WHERE lower(summary) LIKE '%<keyword>%' OR lower(topic) LIKE '%<keyword>%'
ORDER BY ts DESC
LIMIT 20
```

### 5. Consolidating / Superseding Notes
1. Query current `active_notes` for the target `project_id` and `topic` to obtain the existing `note_id`.
2. Call `memory_save_note` with `supersedes_id` set to that `note_id`, merging still-valid facts with the new decision so the summary remains self-contained and concise.
3. Preserve provenance by listing relevant `event_id`s in `source_event_ids` when distilling from raw events.
