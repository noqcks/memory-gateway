# Validation Matrix & Approved Live End-to-End Check Plan

## 1. What HAS Been Tested Locally (Automated & Repeatable)

All tests below run via `cargo test` using **100% synthetic data, dummy credentials, real DuckDB, and an in-process Rust mock R2 S3 server** (verifying AWS SigV4 headers and real `PAR1` Parquet bytes):

- **Persistence & Parquet format (`test_persistence_rest_lifecycle_and_supersession`):**
  - Writing events and notes via REST (`POST /v1/events`, `POST /v1/notes`).
  - Verifying Hive-partitioned object keys (`events/project=<id>/dt=YYYY-MM-DD/<ts>_<id>.parquet`) and valid `PAR1` Parquet magic bytes in mock R2.
  - Temporal note supersession (`supersedes_id` hidden from `active_notes`, preserved in `notes`).
  - Search (`POST /v1/search`), read-only SQL (`POST /v1/query`), verbatim session read (`GET /v1/sessions/{id}`), and security response headers.
- **Streamable HTTP MCP (`test_mcp_streamable_http_end_to_end`):**
  - `initialize`, `notifications/initialized` (`202`), least-privilege `tools/list` filtering, and `tools/call` for `memory_save_event` and `memory_query`.
- **Authentication & Secret Redaction (`test_authentication_and_secret_redaction`):**
  - Missing, malformed, and wrong Bearer tokens rejected (`401`) on both REST and `/mcp`.
  - `/healthz` leaks zero secrets; `Debug` formatting redacts R2 keys and token hashes.
- **Authorization & Project Isolation (`test_authorization_least_privilege_and_project_isolation`):**
  - Read-only token blocked (`403` / MCP `-32003`) from writing events, notes, or calling `/v1/sync`.
  - Write-only token blocked from reading/querying and from writing to unauthorized projects.
  - Project-scoped token (`alpha`) blocked from `beta` via search, session reads, AND arbitrary SQL (`SELECT * FROM events` physically cannot see `beta` rows).
- **SQL Sandbox, Path Traversal & Body Limits (`test_sql_sandbox_injection_path_traversal_and_body_limits`):**
  - Rejects `DROP`, `DELETE`, `INSERT`, multi-statement `;`, `read_text`, `read_parquet`, `duckdb_secrets`, `getenv`, `PRAGMA`, `ATTACH`, `COPY`, and internal `synced_objects` reads (`400`).
  - Rejects path-traversal / key-injection `project_id` values (`../beta`, `alpha/beta`, `project=alpha`, etc.).
  - Rejects oversized request bodies (`413`).
- **Full R2 Recovery Drill (`test_r2_recovery_after_complete_local_cache_wipe`):**
  - Writes synthetic cross-project events + superseded notes → **completely deletes local DuckDB cache** → starts a fresh gateway instance → runs `sync_from_r2()` → verifies 100% lossless recovery, `active_notes` integrity, search recall, and idempotent re-sync (`0` duplicates).
- **Alchemy IaC Typechecking (`cd infra && bun run typecheck`):**
  - Verified TypeScript types against `@alchemy.run/cloudflare` and `effect` (`tsc --noEmit` exits `0`).

---

## 2. What HAS NOT Been Tested Yet (Intentionally Stopped Before Approval)

- **Real Docker image build & runtime (`Dockerfile`):** Not built or executed in Docker yet.
- **Real Cloudflare R2 S3 API compatibility:** Real Cloudflare R2 `PutObject`/`GetObject`/`ListObjectsV2` pagination & SigV4 against `https://<ACCOUNT_ID>.r2.cloudflarestorage.com` (tested against our local mock S3 server only).
- **Alchemy plan & deployment (`bun run plan` / `bun run deploy`):** Requires your own Cloudflare credentials and `memory-gateway.config.json`.
- **Cloudflare Worker → Durable Object → Rust Container HTTP proxying:** End-to-end streaming, headers, latency, and container cold-start behavior on Cloudflare’s network.
- **Real agent clients:** Live tool calls from Antigravity, Codex CLI / Cloud, and Claude Code (local + cloud) against your deployed `https://<your-gateway-host>`.

---

## 3. Approval-Gated Live End-to-End Check Plan

**Do NOT execute any step below until you explicitly approve and verify the target account.**

### Gate 0 — Verify Target Cloudflare Account (Mandatory)
1. Confirm your target Cloudflare Account ID (and optional Zone ID if binding a custom domain) in the Cloudflare Dashboard.
2. Configure a dedicated Alchemy profile (`bunx alchemy profile create <profile> && bunx alchemy profile edit --profile <profile> --add Cloudflare`), copy `memory-gateway.config.example.json` to `memory-gateway.config.json` (gitignored), and set `alchemyProfile`.

### Gate 1 — Generate Scoped Credentials (Approval Required)
1. Create a **private** R2 API Token scoped strictly to `Object Read & Write` on the single `memory-gateway-store` bucket (no Account Admin, no public `r2.dev` URL).
2. Generate per-agent 256-bit random Bearer tokens locally (e.g., `openssl rand -hex 32`) for:
   - `admin-local` (full scopes, `["*"]`)
   - `smoke-test-alpha` (scoped to `["smoke-test"]` only, for live verification)
   - `smoke-test-readonly` (read-only on `["smoke-test"]`)
3. Compute SHA-256 hex digests for `MEMORY_TOKENS_JSON`; store plaintext tokens only in macOS Keychain / cloud secret managers.

### Gate 2 — Dry-Run Plan & Deploy (Approval Required)
1. Build and smoke-test the Linux container locally: `docker build --platform linux/amd64 -t memory-gateway:check .`
2. Run `cd infra && bun run plan` and review every resource to be created (1 private R2 bucket, 1 ContainerApplication, 1 Durable Object + Worker on `*.workers.dev` or your configured `customDomain`).
3. Approve and run `bun run deploy`, injecting R2 credentials and `MEMORY_TOKENS_JSON` securely as container runtime secrets.

### Gate 3 — Live End-to-End Verification Against `https://<your-gateway-host>`
Use **synthetic `project_id: "smoke-test"` data only**:
1. **TLS & Liveness:** `GET https://<your-gateway-host>/healthz` returns `200` over HTTPS with security headers (`nosniff`, `DENY`, `no-store`).
2. **AuthN / AuthZ:** Verify unauthenticated `GET` and `POST` calls return `401`; `smoke-test-readonly` write returns `403`; `smoke-test-alpha` write to `other-project` returns `403`.
3. **Persistence & MCP:** Call `POST https://<your-gateway-host>/mcp` (`initialize`, `tools/list`, `memory_save_event`, `memory_save_note`, `memory_search`, `memory_query`) and confirm the Parquet object appears in your R2 bucket under `events/project=smoke-test/...`.
4. **SQL Sandbox Check:** Confirm `SELECT * FROM read_text('/etc/passwd')` and `DROP TABLE events` return `400`.
5. **Live Recovery Check:** Restart/redeploy the container (clearing ephemeral container disk), call `POST /v1/query`, and verify the synthetic `smoke-test` event and `active_notes` row are automatically rebuilt from R2.
6. **Agent Smoke Checks (one at a time):**
   - Local Antigravity MCP (`https://<your-gateway-host>/mcp` with `Bearer` header).
   - Claude Code (local + cloud via `.mcp.json` using `MEMORY_GATEWAY_URL` + `PERSONAL_MEMORY_GATEWAY_TOKEN`).
   - Local Codex CLI (`~/.codex/config.toml` with `bearer_token_env_var`) and Codex Cloud Setup Script.
7. **Cleanup:** Delete synthetic `events/project=smoke-test/` and `notes/project=smoke-test/` objects from R2 and revoke the temporary `smoke-test-*` tokens.
