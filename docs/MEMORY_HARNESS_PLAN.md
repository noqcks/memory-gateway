# Memory Harness Integration Plan (Least-Privilege)

## 1. Local Configuration & Prerequisites

1. Copy `memory-gateway.config.example.json` to `memory-gateway.config.json` (gitignored) and set your `gatewayUrl`, optional `customDomain`, `alchemyProfile`, and resource names.
2. Ensure the deployed Worker and Container include the `GatewayDO.ts` `Content-Type` preservation fix and `src/server.rs` auth-before-JSON extractor ordering so unauthenticated `POST /v1/search` and `POST /mcp` requests return `401 Unauthorized` (never `415`).

---

## 2. Included Harness Bundle (`harness/`)

- **Antigravity plugin (`harness/antigravity/plugins/personal-memory/`):**
  - `plugin.json`: Native Antigravity plugin manifest (`"disabled": true` until activated).
  - `rules/AGENTS.md`: Always-on rule (when enabled) implementing the "Claude Projects feel" — load `active_notes` for `<project_id>` + `global` on start, attribute `agent`, supersede notes on update, and enforce secret/prompt-injection guardrails.
  - `hooks.json` + `scripts/session_start.sh`: Lightweight, offline `SessionStart` hook deriving `project_id` from the workspace basename and emitting strict protojson `injectSteps`.
  - `skills/project-memory/SKILL.md`: On-demand SQL, cross-agent handoff, session drill-down, and note consolidation runbook.
  - `mcp_config.json.template`: Streamable HTTP MCP template.
- **Cross-harness templates (`harness/CROSS_HARNESS_TEMPLATES.md` & `harness/claude/.mcp.json`):**
  - Secret-free `.mcp.json` using `${MEMORY_GATEWAY_URL}/mcp` and `${PERSONAL_MEMORY_GATEWAY_TOKEN}` for both Claude Code Cloud and local Claude Code.
  - Local Codex CLI `bearer_token_env_var` config and Codex Cloud two-phase read-only Setup Script.
- **Bootstrap script (`harness/scripts/connect-personal-memory.sh`):**
  - Reads `memory-gateway.config.json`, mints least-privilege 256-bit tokens into macOS Keychain without echoing secrets, deploys, runs a synthetic `smoke-test` check, revokes the temporary smoke token, and wires Antigravity.

---

## 3. Least-Privilege Token & Scope Matrix

Mint **separate 256-bit random Bearer tokens** locally (store only SHA-256 hex digests in `MEMORY_TOKENS_JSON`; never reuse one token across harnesses):

| Token ID | Used By | Minimal Scopes | `allowed_projects` | Notes |
| :--- | :--- | :--- | :--- | :--- |
| `antigravity-local` | Antigravity (local) | `events:write`, `notes:write`, `search:read`, `query:read`, `sessions:read` | `["*"]` | Daily orchestrator token — **no `sync:admin`**. |
| `claude-local` | Claude Code (local) | `events:write`, `notes:write`, `search:read`, `query:read`, `sessions:read` | `["*"]` (or active repo slugs) | Bound to local `PERSONAL_MEMORY_GATEWAY_TOKEN` (`authenticated_as = "claude-local"`). |
| `claude-cloud` | Claude Code Cloud | `events:write`, `notes:write`, `search:read`, `query:read`, `sessions:read` | `["*"]` (or cloud repo slugs) | Bound to `PERSONAL_MEMORY_GATEWAY_TOKEN` in Claude Cloud env settings (`authenticated_as = "claude-cloud"`). |
| `codex-local` | Codex (local) | `events:write`, `notes:write`, `search:read`, `query:read`, `sessions:read` | Active repo slugs (or `["*"]`) | Bound to `PERSONAL_MEMORY_GATEWAY_TOKEN` (`authenticated_as = "codex-local"`). |
| `memory-admin-sync` | Manual ops / break-glass | `sync:admin`, `query:read` | `["*"]` | Keychain-only; never placed in agent MCP configs. |
| `smoke-test-rw` | Temporary verification | `events:write`, `notes:write`, `search:read`, `query:read`, `sessions:read` | `["smoke-test"]` | **Revoked automatically** after synthetic smoke check passes. |
