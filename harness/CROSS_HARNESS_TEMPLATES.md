# Cross-Harness Memory Settings Templates (Credential-Free)

All harnesses share the same zero-config `project_id` convention (normalized `git remote get-url origin` as `owner--repo`, plus `"global"` and a lightweight cross-project topic index), the same `active_notes` read-at-start / supersede-at-handoff protocol, and **distinct per-environment least-privilege Bearer tokens** (never reuse one token across harnesses or between local and cloud).

First copy `memory-gateway.config.example.json` to `memory-gateway.config.json` (gitignored) and set your own `gatewayUrl`, optional `customDomain`, and `alchemyProfile`.

---

## 1. Antigravity (Orchestrator — Local)
- **Plugin bundle:** `harness/antigravity/plugins/personal-memory/`
- **Installed path:** `~/.gemini/config/plugins/personal-memory/`
- **MCP config (`mcp_config.json`, `chmod 600`):** Populated by `harness/scripts/connect-personal-memory.sh` from your local Keychain (`antigravity-local`) and `memory-gateway.config.json`; never commit `mcp_config.json`.

---

## 2. Claude Code — Cloud AND Local (`.mcp.json` Route)
`claude mcp add` only updates your local machine and is **not** visible in Claude Code Cloud. To work in **both** Claude Code Cloud and local Claude Code with zero secrets or personal URLs in Git, commit `.mcp.json` (copy from `harness/claude/.mcp.json`) at the root of each repo:

```json
{
  "mcpServers": {
    "personal-memory": {
      "type": "http",
      "url": "${MEMORY_GATEWAY_URL}/mcp",
      "headers": {
        "Authorization": "Bearer ${PERSONAL_MEMORY_GATEWAY_TOKEN}"
      }
    }
  }
}
```

- **In Claude Code Cloud:** Set `MEMORY_GATEWAY_URL` (e.g. `https://<your-worker>.workers.dev` or `https://memory.example.com`) and `PERSONAL_MEMORY_GATEWAY_TOKEN` (dedicated `claude-cloud` token) in Claude Cloud Environment Settings.
- **Locally:** Export `MEMORY_GATEWAY_URL` and `PERSONAL_MEMORY_GATEWAY_TOKEN` from Keychain in your shell profile (`~/.zshrc`):
  ```sh
  export MEMORY_GATEWAY_URL="https://<your-worker>.workers.dev"
  export PERSONAL_MEMORY_GATEWAY_TOKEN="$(security find-generic-password -w -s personal-memory-gateway -a claude-local 2>/dev/null || true)"
  ```
- **In every repo (so Claude Cloud sees the protocol too):** Include a short `CLAUDE.md` (see root `CLAUDE.md` in this repo) telling Claude to query `active_notes` at start and supersede notes at handoff.

---

## 3. Codex (Local CLI)
Add to `~/.codex/config.toml` using a dedicated **`codex-local`** token from an environment variable:

```toml
[mcp_servers.personal-memory]
url = "https://<your-worker>.workers.dev/mcp"
bearer_token_env_var = "PERSONAL_MEMORY_GATEWAY_TOKEN"
```

Export in `~/.zshrc` from Keychain (zero plaintext in files — uses the same `PERSONAL_MEMORY_GATEWAY_TOKEN` env var as local Claude Code, or set a separate env var if you want distinct local Mac tokens):
```sh
export PERSONAL_MEMORY_GATEWAY_TOKEN="$(security find-generic-password -w -s personal-memory-gateway -a codex-local 2>/dev/null || true)"
```

---

## 4. Codex Cloud (Two-Phase Setup-Script Brief — Works Without OAuth)
OpenAI Codex Cloud runs in two phases:
- **Setup phase:** Has outbound internet access and access to Codex Cloud Environment Secrets.
- **Agent phase:** Scrubs environment secrets before the agent starts (and runs offline unless internet access is enabled).

Because hosted ChatGPT custom MCP connectors typically require OAuth (and aren't guaranteed to be injected into every Codex Cloud task), the most reliable zero-OAuth pattern for **Codex Cloud** is a **read-only Setup Script** that pulls `active_notes` via REST before secrets are scrubbed:

1. Mint a read-only token (scopes `["query:read", "search:read"]` only) and set `MEMORY_GATEWAY_URL` + `PERSONAL_MEMORY_GATEWAY_TOKEN` in your Codex Cloud Environment Secrets.
2. Add this snippet to your Codex Cloud **Setup Script** (derives `PROJECT_ID` from `git remote get-url origin` as `owner--repo` and writes `.codex-memory-brief.json` for the agent to read):
   ```sh
   PROJECT_ID="$(git remote get-url origin 2>/dev/null \
     | sed -E 's#/*$##; s#\.git$##; s#^[a-zA-Z0-9+.-]+://[^/]+/##; s#^[^:]+:##' \
     | tr '[:upper:]' '[:lower:]' \
     | sed -E 's#/#--#g; s#[^a-z0-9_-]+#-#g' || basename "$PWD" | tr '[:upper:]' '[:lower:]')"
   if [ -n "${MEMORY_GATEWAY_URL:-}" ] && [ -n "${PERSONAL_MEMORY_GATEWAY_TOKEN:-}" ]; then
     curl -fsS -X POST "${MEMORY_GATEWAY_URL%/}/v1/query" \
       -H "Content-Type: application/json" \
       -H "Authorization: Bearer ${PERSONAL_MEMORY_GATEWAY_TOKEN}" \
       -d "{\"sql\":\"SELECT project_id, topic, agent, ts, summary FROM active_notes WHERE project_id IN ('${PROJECT_ID}', 'global') ORDER BY ts DESC LIMIT 25\"}" \
       > .codex-memory-brief.json || true
   fi
   ```
3. Codex Cloud reads `.codex-memory-brief.json` during coding (with zero secrets left in the agent sandbox), and your orchestrator or reviewer agent writes the durable post-review `memory_save_note` updates back to the gateway.
