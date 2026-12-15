# Repository Agent Instructions (`memory-gateway`)

- Derive `project_id` from the normalized Git `origin` remote (`owner--repo`, e.g. `noqcks--memory-gateway`), plus `global` for cross-project preferences.
- When `personal-memory` MCP tools are connected, load `active_notes` for the current `project_id` and `global` plus the lightweight cross-project topic index (`SELECT project_id, topic, note_id FROM active_notes ORDER BY ts DESC LIMIT 100`) at session start via `memory_query`.
- Persist durable decisions at task/PR completion via `memory_save_note` (passing `supersedes_id` when updating an existing topic) and always set `agent` accurately (`neon`, `claude`, `codex`).
- Never store secrets, tokens, or credentials in memory notes/events or commit them to Git.
- Keep user-specific domains, URLs, and Alchemy profile names inside the gitignored `memory-gateway.config.json` (copy from `memory-gateway.config.example.json`).
