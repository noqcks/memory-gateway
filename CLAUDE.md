# Claude Instructions (`memory-gateway`)

This repository includes `.mcp.json` configured for the `personal-memory` Streamable HTTP MCP server using `MEMORY_GATEWAY_URL` and `PERSONAL_MEMORY_GATEWAY_TOKEN` (works in both local Claude Code and Claude Code Cloud).

- Derive `project_id` from the normalized Git `origin` remote (`owner--repo`, e.g. `noqcks--memory-gateway`), and also read `global` for cross-project preferences.
- Set `agent = "claude"` when calling `memory_save_note` or `memory_save_event`.
- At session start, load active project memory plus the lightweight cross-project topic index via `memory_query`:
  ```sql
  SELECT note_id, project_id, topic, summary, agent, ts
  FROM active_notes
  WHERE project_id IN ('<owner--repo>', 'global')
  ORDER BY ts DESC
  LIMIT 25
  ```
  ```sql
  SELECT project_id, topic, note_id, agent, ts
  FROM active_notes
  ORDER BY ts DESC
  LIMIT 100
  ```
- At task/PR completion, persist durable architectural/UI/review decisions via `memory_save_note`, passing `supersedes_id` whenever updating an existing topic so `active_notes` stays concise.
- Never write secrets, tokens, or credentials into notes or events.
