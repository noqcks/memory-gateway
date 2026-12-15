# Security Design & Residual Risks — `memory-gateway`

## 1. Security Controls Implemented

### Authentication (AuthN)
- **Per-agent Bearer tokens** (`Authorization: Bearer <token>`) with 256-bit random tokens generated separately per client/environment (`mac-local`, `antigravity-remote`, `codex-cloud`, `claude`, etc.).
- **Hashed-at-rest token registry:** The gateway accepts **only** 64-character hex SHA-256 digests (`token_sha256`) in `MEMORY_TOKENS_JSON` / `MEMORY_TOKENS_FILE`—plaintext tokens are never stored in gateway configuration.
- **Constant-time verification:** Presented tokens are hashed with SHA-256 and compared against every configured digest using `subtle::ConstantTimeEq` without short-circuiting, mitigating timing side channels.
- **Unspoofable write provenance:** Every stored event and note records both `agent` (caller-supplied logical agent such as `claude-ui` or `codex`, defaulting to the token’s `principal.id` when omitted) and `authenticated_as` (always stamped server-side from `principal.id` and never overridable by client JSON).

### Least-Privilege Authorization (AuthZ)
- **Explicit permission scopes:** `events:write`, `notes:write`, `search:read`, `query:read`, `sessions:read`, `sync:admin`. Empty permission sets or empty project lists are rejected at startup.
- **Least-privilege MCP discovery:** `tools/list` hides tools the caller’s token does not have permission to invoke, and `tools/call` re-verifies scopes on every invocation.
- **Strict project scoping (`allowed_projects`):**
  - Writes to forbidden projects return `403 Forbidden`.
  - Search & session reads automatically restrict results to `allowed_projects` (and reject explicit queries for forbidden projects with `403`).
  - **SQL row-level isolation:** When a token is scoped to specific projects (`allowed_projects != ["*"]`), `query_sql` materializes a fresh ephemeral temporary DuckDB database containing **only** rows from `allowed_projects` before launching the read-only query subprocess. Forbidden project rows do not physically exist in the query process.

### Sandboxed Read-Only DuckDB SQL Execution
User-supplied SQL in `/v1/query` and MCP `memory_query` passes through **multiple independent defense layers**:
1. **Static SQL validator:** Strips comments/string literals, rejects multiple statements (`;`), requires leading `SELECT`/`WITH`/`DESCRIBE`/`EXPLAIN`, and blocks DDL/DML/meta/file/network keywords (`DROP`, `DELETE`, `INSERT`, `UPDATE`, `COPY`, `ATTACH`, `PRAGMA`, `CALL`, `INSTALL`, `LOAD`, `SET`, `READ_TEXT`, `READ_PARQUET`, `READ_JSON`, `GLOB`, `DUCKDB_SECRETS`, `GETENV`, `CURRENT_SETTING`, `SYNCED_OBJECTS`, etc.).
2. **Process isolation & environment stripping:** Runs inside a fresh child `duckdb` process with `cmd.env_clear()`—R2 credentials (`R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY`) and token hashes are never present in the child environment.
3. **DuckDB engine hardening:** Opened with `-readonly` plus init script:
   ```sql
   SET enable_external_access = false;
   SET lock_configuration = true;
   ```
   Preventing local file reads, HTTP/SSRF requests, and configuration tampering even if a novel SQL function bypassed the static allowlist.
4. **Resource caps:** Hard OS-level timeout (`QUERY_TIMEOUT_MS`, default `5000ms`) with `kill_on_drop(true)` and row truncation (`MAX_QUERY_ROWS`, default `200`).

### Safe Secret Handling & HTTP Hardening
- Custom `Debug` implementations on `AppConfig`, `R2Config`, and `TokenPolicy` redact `access_key_id`, `secret_access_key`, and `token_sha256`.
- Error responses to clients are sanitized (no raw DuckDB stderr, filesystem paths, or R2 credentials).
- `R2_ENDPOINT` enforces `https://` in production (`http://127.0.0.1` / `localhost` permitted only for local testing).
- Strict `project_id` validation (`^[a-z0-9][a-z0-9._-]{0,63}$`, no `..`) blocks R2 key injection and path traversal.
- Request body size cap (`MAX_BODY_BYTES`, default 2 MiB) via `RequestBodyLimitLayer`.
- Defensive HTTP response headers on every response: `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Cache-Control: no-store, max-age=0`, `Referrer-Policy: no-referrer`.

---

## 2. Residual Risks (Read Carefully Before Going Live)

1. **Unfiltered logs in R2 (highest security risk):**
   - Per your preference, the gateway stores raw event content **without secret redaction**. Any `.env` dump, API key, JWT, cookie, or private key logged by an agent persists permanently in R2.
   - **Blast radius:** Any compromised cross-project (`allowed_projects: ["*"]`) token—or a prompt-injected agent holding one—can query `SELECT content FROM events WHERE content LIKE '%KEY%'` and exfiltrate secrets across all projects, or pull secrets from one tool’s logs into another LLM vendor’s inference API.
   - **Mitigations available:** Use project-scoped tokens for untrusted repos/cloud agents; restrict `query:read` to trusted coordinators (e.g., Gemini 4 Neon); keep the R2 bucket strictly private; rotate any leaked token immediately.
2. **Unfiltered binary/blob bloat:**
   - Logging multi-megabyte base64 screenshots, lockfile diffs, or raw build dumps will inflate Parquet size, slow cold-start R2 sync, and degrade search relevance / LLM token efficiency. Keep client hooks/wrappers from uploading raw binary blobs even if text logs remain unfiltered.
3. **Static Bearer tokens vs. short-lived OAuth:**
   - Static Bearer tokens do not auto-expire. Rotate them periodically, store them only in OS Keychain / Antigravity Network Secrets / cloud secret managers, and **never** commit them to Git.
4. **No built-in per-IP rate limiting inside the Rust binary:**
   - Rely on Cloudflare WAF / Edge Rate Limiting on your gateway hostname to throttle brute-force or abusive traffic before it wakes the container.
5. **Cloudflare Container single-instance availability & cold starts:**
   - `maxInstances: 1` avoids DuckDB multi-writer conflicts, but container restarts rebuild the local cache from R2 (adding startup latency as object count grows until periodic Parquet compaction is added).
6. **In-flight durability gap (client outbox RPO):**
   - Once the gateway returns `201 Created`, the Parquet file is already written to R2. However, events buffered on a laptop or unsent by a crashed cloud agent before calling the gateway are not yet in R2.
7. **Target Cloudflare account verification:**
   - Because Alchemy uses your local Cloudflare profile (`~/.alchemy/profiles.json`), deploying under the wrong profile could target the wrong Cloudflare account. Set a dedicated `alchemyProfile` in your gitignored `memory-gateway.config.json` and always verify your target Cloudflare Account ID before running `bun run plan` or `bun run deploy`.
