#!/usr/bin/env bash
# Turnkey, zero-echo bootstrap script for personal-memory-gateway.
#
# Runs every step in the exact right order WITHOUT printing secrets or writing
# plaintext credentials into Git:
#   1. Mints 6 least-privilege 256-bit Bearer tokens into macOS Keychain
#      (`antigravity-local`, `claude-local`, `claude-cloud`, `codex-local`,
#       `memory-admin-sync`, plus temporary `smoke-test-rw`).
#   2. Redeploys the stack (`memory-gateway.config.json` settings + local state
#      by default) with the GatewayDO Content-Type & Rust auth fixes.
#   3. Verifies unauthenticated probes (`GET /healthz` -> 200, `POST /v1/search` -> 401,
#      `POST /mcp` -> 401 — confirming HTTP 415 is resolved).
#   4. Runs synthetic authenticated MCP smoke test with `smoke-test-rw` on
#      `project_id="smoke-test"` and verifies 403 on other projects.
#   5. Revokes `smoke-test-rw` from `MEMORY_TOKENS_JSON` and Keychain, then
#      redeploys with only the 5 long-lived least-privilege tokens.
#   6. Wires `~/.gemini/config/plugins/personal-memory/mcp_config.json` (chmod 600)
#      and enables the Antigravity plugin, then prints zero-echo commands for
#      Claude Cloud (`claude-cloud`), local Claude (`claude-local`), and Codex (`codex-local`).
#
# Usage:
#   ./harness/scripts/connect-personal-memory.sh --dry-run   # offline check only
#   ./harness/scripts/connect-personal-memory.sh             # live execution
set -euo pipefail

DRY_RUN=0
if [[ "${1:-}" == "--dry-run" ]]; then
  DRY_RUN=1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
INFRA_DIR="${REPO_ROOT}/infra"
BUN_BIN="${BUN_BIN:-$HOME/.bun/bin/bun}"
if [[ ! -x "${BUN_BIN}" ]]; then
  BUN_BIN="$(command -v bun)"
fi

CONFIG_FILE="${MEMORY_GATEWAY_CONFIG:-${REPO_ROOT}/memory-gateway.config.json}"
if [[ -f "${CONFIG_FILE}" ]]; then
  CFG_GATEWAY_URL="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("gatewayUrl",""))' "${CONFIG_FILE}")"
  CFG_CUSTOM_DOMAIN="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("customDomain",""))' "${CONFIG_FILE}")"
  CFG_STATE_STORE="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("stateStore","local"))' "${CONFIG_FILE}")"
else
  CFG_GATEWAY_URL=""
  CFG_CUSTOM_DOMAIN=""
  CFG_STATE_STORE="local"
fi

GATEWAY_URL="${MEMORY_GATEWAY_URL:-${GATEWAY_URL:-${CFG_GATEWAY_URL:-https://memory-gateway.example.workers.dev}}}"
STATE_STORE="${MEMORY_STATE_STORE:-${CFG_STATE_STORE:-local}}"
CUSTOM_DOMAIN="${MEMORY_CUSTOM_DOMAIN:-${CFG_CUSTOM_DOMAIN:-}}"
KEYCHAIN_SERVICE="personal-memory-gateway"
PLUGIN_DIR="$HOME/.gemini/config/plugins/personal-memory"

TOKEN_IDS=(
  "antigravity-local"
  "claude-local"
  "claude-cloud"
  "codex-local"
  "memory-admin-sync"
)

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "ERROR: required command not found: $1" >&2
    exit 1
  fi
}

for cmd in openssl python3 curl security; do
  require_cmd "$cmd"
done

if [[ ! -x "${BUN_BIN}" ]]; then
  echo "ERROR: bun binary not found at ${BUN_BIN}" >&2
  exit 1
fi

sha256_hex() {
  printf '%s' "$1" | shasum -a 256 | awk '{print $1}'
}

keychain_get() {
  security find-generic-password -w -s "${KEYCHAIN_SERVICE}" -a "$1" 2>/dev/null || true
}

keychain_set() {
  local account="$1"
  local secret="$2"
  security add-generic-password -U -s "${KEYCHAIN_SERVICE}" -a "${account}" -w "${secret}" >/dev/null
}

keychain_del() {
  security delete-generic-password -s "${KEYCHAIN_SERVICE}" -a "$1" >/dev/null 2>&1 || true
}

build_tokens_json() {
  local include_smoke="$1"
  python3 - "$include_smoke" <<'PY'
import json, os, sys

include_smoke = sys.argv[1] == "1"
agent_perms = [
    "events:write",
    "notes:write",
    "search:read",
    "query:read",
    "sessions:read",
]

entries = [
    {
        "id": "antigravity-local",
        "token_sha256": os.environ["HASH_ANTIGRAVITY_LOCAL"],
        "permissions": agent_perms,
        "allowed_projects": ["*"],
    },
    {
        "id": "claude-local",
        "token_sha256": os.environ["HASH_CLAUDE_LOCAL"],
        "permissions": agent_perms,
        "allowed_projects": ["*"],
    },
    {
        "id": "claude-cloud",
        "token_sha256": os.environ["HASH_CLAUDE_CLOUD"],
        "permissions": agent_perms,
        "allowed_projects": ["*"],
    },
    {
        "id": "codex-local",
        "token_sha256": os.environ["HASH_CODEX_LOCAL"],
        "permissions": agent_perms,
        "allowed_projects": ["*"],
    },
    {
        "id": "memory-admin-sync",
        "token_sha256": os.environ["HASH_MEMORY_ADMIN_SYNC"],
        "permissions": ["sync:admin", "query:read"],
        "allowed_projects": ["*"],
    },
]

if include_smoke:
    entries.append(
        {
            "id": "smoke-test-rw",
            "token_sha256": os.environ["HASH_SMOKE_TEST_RW"],
            "permissions": agent_perms,
            "allowed_projects": ["smoke-test"],
        }
    )

print(json.dumps(entries, separators=(",", ":")))
PY
}

if [[ "${DRY_RUN}" -eq 1 ]]; then
  echo "[dry-run] Validating script logic and token policy builder with synthetic hashes..."
  HASH_ANTIGRAVITY_LOCAL="$(sha256_hex "synthetic-antigravity")" \
  HASH_CLAUDE_LOCAL="$(sha256_hex "synthetic-claude-local")" \
  HASH_CLAUDE_CLOUD="$(sha256_hex "synthetic-claude-cloud")" \
  HASH_CODEX_LOCAL="$(sha256_hex "synthetic-codex")" \
  HASH_MEMORY_ADMIN_SYNC="$(sha256_hex "synthetic-admin")" \
  HASH_SMOKE_TEST_RW="$(sha256_hex "synthetic-smoke")" \
    python3 -c '
import json, subprocess, sys
' >/dev/null

  export HASH_ANTIGRAVITY_LOCAL="$(sha256_hex "synthetic-antigravity")"
  export HASH_CLAUDE_LOCAL="$(sha256_hex "synthetic-claude-local")"
  export HASH_CLAUDE_CLOUD="$(sha256_hex "synthetic-claude-cloud")"
  export HASH_CODEX_LOCAL="$(sha256_hex "synthetic-codex")"
  export HASH_MEMORY_ADMIN_SYNC="$(sha256_hex "synthetic-admin")"
  export HASH_SMOKE_TEST_RW="$(sha256_hex "synthetic-smoke")"

  with_smoke="$(build_tokens_json 1)"
  without_smoke="$(build_tokens_json 0)"
  python3 - "$with_smoke" "$without_smoke" <<'PY'
import json, sys
ws = json.loads(sys.argv[1])
wos = json.loads(sys.argv[2])
assert len(ws) == 6, f"expected 6 entries with smoke token, got {len(ws)}"
assert len(wos) == 5, f"expected 5 entries after revocation, got {len(wos)}"
ids_wos = {e["id"] for e in wos}
assert ids_wos == {"antigravity-local", "claude-local", "claude-cloud", "codex-local", "memory-admin-sync"}
for e in ws:
    assert set(e.keys()) == {"id", "token_sha256", "permissions", "allowed_projects"}, f"Bad TokenPolicy schema: {e.keys()}"
    assert len(e["token_sha256"]) == 64
for e in wos:
    if e["id"] != "memory-admin-sync":
        assert "sync:admin" not in e["permissions"]
smoke = [e for e in ws if e["id"] == "smoke-test-rw"][0]
assert smoke["allowed_projects"] == ["smoke-test"]
print("[dry-run] PASS: 6-token bootstrap / 5-token post-revocation least-privilege policy validated")
PY
  echo "[dry-run] Target gateway URL: ${GATEWAY_URL}"
  echo "[dry-run] Infra dir: ${INFRA_DIR}"
  echo "[dry-run] Antigravity plugin dir: ${PLUGIN_DIR}"
  exit 0
fi

# ---- Live execution (interactive, zero-echo for secrets) ----
echo "=== Step 1: Collect Cloudflare/R2 deploy inputs (silent, zero echo) ==="
if [[ -z "${PERSONAL_CF_ACCOUNT_ID:-}" ]]; then
  read -r -p "PERSONAL_CF_ACCOUNT_ID (32-char personal Cloudflare Default Account ID): " PERSONAL_CF_ACCOUNT_ID
fi
if [[ -z "${R2_ACCESS_KEY_ID:-}" ]]; then
  read -r -s -p "R2_ACCESS_KEY_ID (bucket-scoped to personal-memory-gateway-store): " R2_ACCESS_KEY_ID
  echo ""
fi
if [[ -z "${R2_SECRET_ACCESS_KEY:-}" ]]; then
  read -r -s -p "R2_SECRET_ACCESS_KEY: " R2_SECRET_ACCESS_KEY
  echo ""
fi

if [[ -z "${PERSONAL_CF_ACCOUNT_ID}" || -z "${R2_ACCESS_KEY_ID}" || -z "${R2_SECRET_ACCESS_KEY}" ]]; then
  echo "ERROR: PERSONAL_CF_ACCOUNT_ID, R2_ACCESS_KEY_ID, and R2_SECRET_ACCESS_KEY are required." >&2
  exit 1
fi

echo "=== Step 2: Mint/ensure 5 least-privilege tokens + temporary smoke-test-rw in macOS Keychain ==="
for id in "${TOKEN_IDS[@]}"; do
  existing="$(keychain_get "$id")"
  if [[ -z "${existing}" ]]; then
    tok="$(openssl rand -hex 32)"
    keychain_set "$id" "$tok"
    echo "  minted new Keychain token for ${id}"
  else
    echo "  reusing existing Keychain token for ${id}"
  fi
done

SMOKE_TOKEN="$(openssl rand -hex 32)"
keychain_set "smoke-test-rw" "${SMOKE_TOKEN}"

export HASH_ANTIGRAVITY_LOCAL="$(sha256_hex "$(keychain_get antigravity-local)")"
export HASH_CLAUDE_LOCAL="$(sha256_hex "$(keychain_get claude-local)")"
export HASH_CLAUDE_CLOUD="$(sha256_hex "$(keychain_get claude-cloud)")"
export HASH_CODEX_LOCAL="$(sha256_hex "$(keychain_get codex-local)")"
export HASH_MEMORY_ADMIN_SYNC="$(sha256_hex "$(keychain_get memory-admin-sync)")"
export HASH_SMOKE_TEST_RW="$(sha256_hex "${SMOKE_TOKEN}")"

deploy_with_tokens() {
  local tokens_json="$1"
  (
    cd "${INFRA_DIR}"
    MEMORY_STATE_STORE="${STATE_STORE}" \
    MEMORY_CUSTOM_DOMAIN="${CUSTOM_DOMAIN}" \
    PERSONAL_CF_ACCOUNT_ID="${PERSONAL_CF_ACCOUNT_ID}" \
    R2_ACCESS_KEY_ID="${R2_ACCESS_KEY_ID}" \
    R2_SECRET_ACCESS_KEY="${R2_SECRET_ACCESS_KEY}" \
    MEMORY_TOKENS_JSON="${tokens_json}" \
      "${BUN_BIN}" run deploy
  )
}

echo "=== Step 3: Redeploy memory-gateway (state=${STATE_STORE}, profile from memory-gateway.config.json) ==="
deploy_with_tokens "$(build_tokens_json 1)"

echo "=== Step 4: Verify unauthenticated endpoints (confirm 415 is resolved -> 401) ==="
health_code="$(curl -sS -o /dev/null -w '%{http_code}' "${GATEWAY_URL}/healthz")"
sess_code="$(curl -sS -o /dev/null -w '%{http_code}' "${GATEWAY_URL}/v1/sessions/test")"
search_code="$(curl -sS -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d '{}' "${GATEWAY_URL}/v1/search")"
mcp_code="$(curl -sS -o /dev/null -w '%{http_code}' -X POST -H 'Content-Type: application/json' -d '{"jsonrpc":"2.0","id":1,"method":"ping"}' "${GATEWAY_URL}/mcp")"

echo "  GET /healthz -> ${health_code}"
echo "  GET /v1/sessions/test -> ${sess_code}"
echo "  POST /v1/search (unauth) -> ${search_code}"
echo "  POST /mcp (unauth) -> ${mcp_code}"
if [[ "${health_code}" != "200" || "${sess_code}" != "401" || "${search_code}" != "401" || "${mcp_code}" != "401" ]]; then
  echo "ERROR: Unexpected unauthenticated status codes!" >&2
  exit 1
fi

echo "=== Step 5: Synthetic authenticated MCP smoke test (project_id=smoke-test only) ==="
mcp_call() {
  local payload="$1"
  curl -sS -f -X POST "${GATEWAY_URL}/mcp" \
    -H "Content-Type: application/json" \
    -H "Accept: application/json, text/event-stream" \
    -H "Authorization: Bearer ${SMOKE_TOKEN}" \
    -d "${payload}"
}

init_resp="$(mcp_call '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}')"
tools_resp="$(mcp_call '{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}')"
save_resp="$(mcp_call '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_save_note","arguments":{"project_id":"smoke-test","topic":"bootstrap-smoke","agent":"smoke-test","summary":"Synthetic smoke test verification note."}}}')"
query_resp="$(mcp_call '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"memory_query","arguments":{"sql":"SELECT project_id, topic, authenticated_as FROM active_notes WHERE project_id = '\''smoke-test'\'' LIMIT 5"}}}')"
denied_code="$(curl -sS -o /dev/null -w '%{http_code}' -X POST "${GATEWAY_URL}/v1/notes" \
  -H "Content-Type: application/json" \
  -H "Authorization: Bearer ${SMOKE_TOKEN}" \
  -d '{"project_id":"forbidden-project","topic":"t","summary":"must be denied"}')"

python3 - "${init_resp}" "${tools_resp}" "${save_resp}" "${query_resp}" "${denied_code}" <<'PY'
import json, sys
init, tools, save, query, denied_code = sys.argv[1:]
assert json.loads(init)["result"]["serverInfo"]["name"] == "memory-gateway"
tool_names = {t["name"] for t in json.loads(tools)["result"]["tools"]}
assert {"memory_search", "memory_query", "memory_save_note", "memory_save_event"}.issubset(tool_names)
save_obj = json.loads(save)["result"]["structuredContent"]
assert save_obj["project_id"] == "smoke-test"
assert save_obj["authenticated_as"] == "smoke-test-rw"
q_obj = json.loads(query)["result"]["structuredContent"]
assert q_obj["row_count"] >= 1
assert denied_code == "403", f"Expected 403 for cross-project write, got {denied_code}"
print("  PASS: MCP initialize, tools/list, memory_save_note, memory_query, and 403 project isolation verified")
PY

echo "=== Step 6: Revoke temporary smoke-test-rw token and finalize deploy ==="
keychain_del "smoke-test-rw"
unset SMOKE_TOKEN HASH_SMOKE_TEST_RW
deploy_with_tokens "$(build_tokens_json 0)"

echo "=== Step 7: Wire Antigravity plugin MCP config (chmod 600) and enable plugin ==="
mkdir -p "${PLUGIN_DIR}"
cp -R "${REPO_ROOT}/harness/antigravity/plugins/personal-memory/." "${PLUGIN_DIR}/"
chmod +x "${PLUGIN_DIR}/scripts/session_start.sh"

umask 077
ANTIGRAVITY_TOK="$(keychain_get antigravity-local)" python3 - "${PLUGIN_DIR}" "${GATEWAY_URL}" <<'PY'
import json, os, pathlib, sys
plugin_dir = pathlib.Path(sys.argv[1])
url = sys.argv[2].rstrip("/") + "/mcp"
tok = os.environ["ANTIGRAVITY_TOK"]
cfg = {
    "mcpServers": {
        "personal-memory": {
            "url": url,
            "serverUrl": url,
            "headers": {
                "Authorization": f"Bearer {tok}",
            },
        }
    }
}
mcp_path = plugin_dir / "mcp_config.json"
mcp_path.write_text(json.dumps(cfg, indent=2) + "\n")
os.chmod(mcp_path, 0o600)

pj_path = plugin_dir / "plugin.json"
pj = json.loads(pj_path.read_text())
pj["disabled"] = False
pj_path.write_text(json.dumps(pj, indent=2) + "\n")
PY

cat <<EOF

=== Done! Final User Handoff (Zero Secrets Printed) ===

1. Antigravity:
   - Plugin installed & enabled at ~/.gemini/config/plugins/personal-memory/
   - Reload Antigravity (or check MCP Servers) to confirm \`personal-memory\` is connected.

2. Claude Code Cloud (uses repo-level \`.mcp.json\` with \`\${MEMORY_GATEWAY_URL}\` + \`\${PERSONAL_MEMORY_GATEWAY_TOKEN}\`):
   - Set MEMORY_GATEWAY_URL in Claude Cloud Environment Settings to:
       ${GATEWAY_URL}
   - Copy your dedicated \`claude-cloud\` token to clipboard without printing:
       security find-generic-password -w -s personal-memory-gateway -a claude-cloud | pbcopy
   - Paste it into Claude Code Cloud Environment Settings as:
       PERSONAL_MEMORY_GATEWAY_TOKEN
   - Copy \`.mcp.json\` (from \`harness/claude/.mcp.json\`) into any other repo you open in Claude Cloud.

3. Local Mac shell (\`~/.zshrc\`) for Claude Code + Codex:
   Add these Keychain-backed lines (no plaintext secrets on disk):
     export MEMORY_GATEWAY_URL="${GATEWAY_URL}"
     export PERSONAL_MEMORY_GATEWAY_TOKEN="\$(security find-generic-password -w -s personal-memory-gateway -a claude-local 2>/dev/null || true)"

4. Codex MCP config (\`~/.codex/config.toml\`):
     [mcp_servers.personal-memory]
     url = "${GATEWAY_URL%/}/mcp"
     bearer_token_env_var = "PERSONAL_MEMORY_GATEWAY_TOKEN"
EOF
