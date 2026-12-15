# System Design — `memory-gateway`

## 1. Design Goals

Grounded in [*The Bitter Lesson for Agent Memory*](https://hatchery.build/blog/the-bitter-lesson-for-agent-memory) (deferring compression until query time over an immutable raw log, with lightweight derived views):

1. **Single durable source of truth in Cloudflare R2:** Immutable, append-only Parquet files stored in one private R2 bucket. Every local or container DuckDB file is a **disposable cache** rebuildable from R2.
2. **One shared interface for local and cloud agents:** Exposes both **MCP Streamable HTTP** (`POST /mcp`) and **REST/JSON** (`POST /v1/*`, `GET /v1/sessions/{session_id}`) over HTTPS at your `workers.dev` URL or optional custom domain configured in `memory-gateway.config.json`.
3. **Cross-project memory with project isolation:** One bucket spans all projects (`project_id` + `repo_url` metadata), while per-token `allowed_projects` enforces strict boundaries whenever an agent should be restricted.
4. **Least privilege & defense-in-depth:** Per-agent SHA-256 hashed Bearer tokens, fine-grained permission scopes, and air-gapped read-only DuckDB query execution.

---

## 2. R2 Object Layout & SQL Schema

### Immutable R2 Parquet Keys
Every write creates a brand-new, uniquely named Parquet file (zero overwrites, zero multi-writer R2 conflicts):

- **Events (L2 lossless log):**
  `events/project=<project_id>/dt=YYYY-MM-DD/<YYYYMMDDTHHMMSSZ>_<event_id>.parquet`
- **Notes (L0/L1 curated decisions & summaries):**
  `notes/project=<project_id>/<YYYYMMDDTHHMMSSZ>_<note_id>.parquet`

`project_id` is strictly validated (`^[a-z0-9][a-z0-9._-]{0,63}$`, no `..`) so object keys cannot suffer path traversal or Hive-partition injection.

### DuckDB Tables & Views

```sql
CREATE TABLE events (
    event_id          VARCHAR PRIMARY KEY,
    ts                VARCHAR NOT NULL,
    project_id        VARCHAR NOT NULL,
    repo_url          VARCHAR NOT NULL,
    session_id        VARCHAR NOT NULL,
    source_session_id VARCHAR NOT NULL,          -- opaque upstream session ID for provenance
    session_date      VARCHAR NOT NULL,          -- upstream session date/timestamp
    turn_index        BIGINT NOT NULL,           -- 0-based turn order within source session
    agent             VARCHAR DEFAULT 'unknown', -- producing AI agent (explicit or token id)
    authenticated_as  VARCHAR DEFAULT '',        -- server-stamped Bearer token id (unspoofable)
    tool              VARCHAR NOT NULL,          -- 'antigravity' | 'codex' | 'claude' | 'cursor'
    model             VARCHAR NOT NULL,
    role              VARCHAR NOT NULL,
    event_type        VARCHAR NOT NULL,          -- 'turn' | 'review' | 'diff' | 'note'
    pr_ref            VARCHAR NOT NULL,
    files_json        VARCHAR NOT NULL,          -- JSON array of file paths
    content           VARCHAR NOT NULL
);

CREATE TABLE notes (
    note_id               VARCHAR PRIMARY KEY,
    ts                    VARCHAR NOT NULL,
    project_id            VARCHAR NOT NULL,          -- project slug or 'global'
    topic                 VARCHAR NOT NULL,
    agent                 VARCHAR DEFAULT 'unknown', -- producing AI agent (explicit or token id)
    authenticated_as      VARCHAR DEFAULT '',        -- server-stamped Bearer token id (unspoofable)
    tool                  VARCHAR DEFAULT '',
    model                 VARCHAR DEFAULT '',
    supersedes_id         VARCHAR NOT NULL,          -- empty or prior note_id
    source_event_ids_json VARCHAR NOT NULL,          -- JSON array citing events.event_id
    summary               VARCHAR NOT NULL
);

CREATE OR REPLACE VIEW active_notes AS
SELECT * FROM notes
WHERE note_id NOT IN (
    SELECT supersedes_id FROM notes
    WHERE supersedes_id IS NOT NULL AND supersedes_id <> ''
);
```

An internal `synced_objects(object_key, synced_at)` table tracks ingested R2 keys for idempotent incremental sync and is **blocked** from user SQL queries.

---

## 3. HTTP & MCP API Reference

All endpoints except `GET /healthz` require `Authorization: Bearer <token>`.

### REST Endpoints
| Method & Path | Required Scope | Behavior |
| :--- | :--- | :--- |
| `GET /healthz` | None | Minimal liveness JSON (`{"status":"ok","service":"memory-gateway"}`), no secrets or internals. |
| `POST /v1/events` | `events:write` + project allowed | Validates event (preserving `source_session_id`, `session_date`, `turn_index`), converts to Parquet via DuckDB, uploads to R2 via AWS SigV4, ingests into local cache. |
| `POST /v1/events/batch` | `events:write` + project allowed | Writes up to 2,000 same-project events into one immutable Parquet object in R2 + local cache. |
| `POST /v1/notes` | `notes:write` + project allowed | Appends immutable note (with optional `supersedes_id` and `source_event_ids`) to R2 Parquet + cache. |
| `POST /v1/search` | `search:read` | Ranked search across `events` and `active_notes`, or IDF-weighted BM25 session retrieval (`group_by_session: true`) returning distinct `source_session_id` provenance and match ratios. |
| `POST /v1/query` | `query:read` | Executes a single sandboxed read-only DuckDB SQL query (`SELECT`/`WITH`/`DESCRIBE`/`EXPLAIN`), scoped to allowed projects. |
| `GET /v1/sessions/{session_id}` | `sessions:read` | Returns verbatim ordered events for `session_id` filtered to allowed projects. |
| `POST /v1/sync` | `sync:admin` | Incrementally lists and ingests any unseen Parquet objects from R2 into the local cache. |

### Streamable HTTP MCP (`POST /mcp`)
Implements JSON-RPC 2.0 (`protocolVersion: "2025-03-26"`):
- `initialize`, `notifications/initialized` (`202 Accepted`), `ping`
- `tools/list` — **least-privilege filtered**: only returns tools permitted by the caller’s token scopes.
- `tools/call`:
  - `memory_search` (`search:read`)
  - `memory_query` (`query:read`)
  - `memory_read_session` (`sessions:read`)
  - `memory_save_event` (`events:write`)
  - `memory_save_note` (`notes:write`)

---

## 4. Write Serialization & R2 Recovery Model

- **Local DuckDB cache writes** are serialized through an in-process async `tokio::sync::Mutex`, matching DuckDB’s single-writer constraint inside the single container (`maxInstances: 1`).
- **Write durability order:** Parquet bytes are uploaded to R2 (`PutObject`) **before** ingesting into the local DuckDB cache, so a successful `201 Created` guarantees the object reached R2 first.
- **Cold-start / disaster recovery & legacy Parquet compatibility:** On startup (or via `POST /v1/sync`), the gateway runs idempotent `ALTER TABLE ... ADD COLUMN IF NOT EXISTS ... DEFAULT ...` migrations on any existing local DuckDB cache, lists `events/` and `notes/` in R2, downloads any unseen `.parquet` files, and imports them via `INSERT OR IGNORE INTO <table> BY NAME`. Legacy R2 Parquet files written prior to adding `agent`/`authenticated_as` ingest cleanly without rewriting historical R2 objects, receiving `agent = 'unknown'` and `authenticated_as = ''`.

---

## 5. Alchemy Infrastructure as Code (`infra/`)

Because Alchemy is TypeScript-only and Cloudflare Containers require a fronting Worker + Durable Object:
- `infra/alchemy.run.ts` — Declares the private `Cloudflare.R2.Bucket` and deploys the fronting Worker using settings from `memory-gateway.config.json`.
- `infra/src/MemoryContainer.ts` — Builds the Rust multi-stage Chainguard `Dockerfile` (`maxInstances: 1`, `instanceType: "basic"`).
- `infra/src/GatewayDO.ts` — Single Durable Object owning the container lifecycle and forwarding HTTP requests (preserving `Authorization`, `Content-Type`, and MCP headers) to container TCP port `8080`.
- `infra/src/Worker.ts` — Edge Worker serving on `*.workers.dev` (or optional `customDomain` from `memory-gateway.config.json`) and routing to the `"primary"` `PersonalGatewayDO`.

### Optional Future Enhancements (Not Built in v0.1)
- **DuckDB `fts` extension (BM25):** Current search uses parameterized multi-term SQL relevance scoring so tests run 100% offline with zero extension downloads; adding DuckDB’s `fts` extension in the container image is straightforward once deployed.
- **Periodic Parquet compaction:** Once thousands of daily files accumulate in R2, compact older months into monthly Parquet files (`events/project=<id>/month=YYYY-MM/compacted.parquet`) so `ListObjectsV2` stays fast.
