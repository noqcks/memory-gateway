# memory-gateway

One shared project memory for every AI coding agent you use.

You switch between Claude Code, Codex, and Antigravity, and each one forgets what the others learned. `memory-gateway` gives them all one place to read and write project memory. You own that place, and you can query it with SQL.

## Why we built it

We use several coding harnesses: Antigravity (Gemini), Claude Code on a Mac and in the cloud, and Codex on a Mac and in the cloud. Each vendor keeps its own memory, so a decision made in one tool never reaches the others.

We wanted:

- The feel of Claude Projects memory, but in any harness.
- SQL as a first-class way to ask questions about past work.
- One durable store we own in Cloudflare R2, not a file on one laptop.

We kept it small on purpose:

| Piece | Choice |
|---|---|
| Server | Rust |
| Query engine | DuckDB CLI |
| Storage | Immutable Parquet files in R2 |
| Runtime | Cloudflare Workers + Containers |
| Infra as code | Alchemy (TypeScript) |
| Base images | Chainguard |
| Vector DB | None |
| LLM calls inside the gateway | None |

With no vector database and no LLM calls, the same input always gives the same output. It costs about $5–$8 a month on Workers Paid plus the R2 free tier.

## Ideas that shaped the design

- [The Bitter Lesson for Agent Memory](https://hatchery.build/blog/the-bitter-lesson-for-agent-memory) is the core idea: append-only logs plus search and SQL beat complex hand-built memory ontologies. We also took the scaling and cost counterpoint into account ([nikos1 on X](https://x.com/nikos1/status/2128779170847334432)).
- Shared DuckDB/ClickHouse event sink with SQL tools ([arjunkmrm on X](https://x.com/arjunkmrm/status/2128825445588308271)).
- [OptMem](https://github.com/VictorTaelin/OptMem): append-only log and summary tree ideas.

We studied these approaches and chose simpler designs instead:

- Star-schema hot/warm/cold DAG summaries ([teodorio on X](https://x.com/teodorio/status/2024978339669115385)).
- Embeddings + Turbopuffer + nightly compression ([paularambles on X](https://x.com/paularambles/status/2008964514356793358)).
- Hierarchical consolidation / Honcho ([systematicls on X](https://x.com/systematicls/status/2039918339582255317)).

Our retrieval evaluation follows [LongMemEval-S direct retrieval](https://github.com/rohitg00/agentmemory/blob/main/docs/benchmarks/2026-10-28-retrieval-evaluation.md). It is separate from the functional and security tests.

## What we store

Immutable **Apache Parquet** files in a private R2 bucket are the source of truth. On cold start, the gateway rebuilds a local, temporary **DuckDB** cache from them. The rebuild is idempotent (`INSERT OR IGNORE ... BY NAME`), so running it twice gives the same result.

There are two tables and one view.

### `events`: raw turns, append-only

Path: `events/project=<project_id>/dt=YYYY-MM-DD/<ts>_<event_id>.parquet`

Columns: `event_id`, `ts`, `project_id`, `repo_url`, `session_id`, `source_session_id`, `session_date`, `turn_index`, `agent`, `authenticated_as`, `tool`, `model`, `role`, `event_type`, `pr_ref`, `files_json`, `content`

### `notes`: curated decisions that should last

Path: `notes/project=<project_id>/<ts>_<note_id>.parquet`

Columns: `note_id`, `ts`, `project_id`, `topic`, `agent`, `authenticated_as`, `tool`, `model`, `supersedes_id`, `source_event_ids_json`, `summary`

### `active_notes`: view

This view hides any note whose `note_id` appears in another note's `supersedes_id`. The full history stays in R2, but agents only see the current version of each note.

## How agents read and write memory

One HTTPS gateway serves both **Streamable HTTP MCP** (`/mcp`) and **REST** (`/v1/*`).

| Tool | What it does |
|---|---|
| `memory_query` | Read-only DuckDB SQL in a sandbox (`env_clear()`, `-readonly`, `enable_external_access=false`, `lock_configuration=true`) |
| `memory_search` | Lexical BM25 search grouped by session, with `source_session_id` provenance |
| `memory_read_session` | Read one session's turns |
| `memory_save_note` | Save a curated note |
| `memory_save_event` | Save one raw event |
| `memory_save_events_batch` | Save many raw events |

### When agents use it

An MCP server does not add anything to the system prompt by itself. To get the Claude Projects feel, we pair the gateway with a short routine in each harness's instructions.

**At session start:** run `memory_query` on `active_notes` for the current repo's normalized Git `origin` remote (`owner--repo`) and `global`, plus a lightweight cross-project topic index (so multi-repo or umbrella notes are never missed):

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

If the task mentions an earlier bug or PR, also run `memory_search`.

**At the end of a task or PR:** call `memory_save_note`. If the note updates an existing topic, pass `supersedes_id`. Aim for 10–30 short notes per project, and keep raw logs out of notes.

## How memory is scoped

### Projects and agents

- `project_id` is derived automatically from `git remote get-url origin` (`owner--repo`, lowercased), so worktrees, renamed clones, laptops, and cloud containers all resolve to the same slug with zero per-repo config files.
- `global` holds preferences and standards for all projects.
- The startup topic index lets an agent spot related notes across sibling repos or umbrella project slugs without hardcoding project maps.
- Every record has two identity fields:
  - `agent` is the name the client reports, such as `claude`, `codex`, or `neon`.
  - `authenticated_as` is set by the server from the token's `id`, so a client cannot fake it.

### Auth and isolation

- Each harness gets its own 256-bit Bearer token.
- The gateway stores only SHA-256 hashes (`token_sha256`) and checks tokens in constant time.
- Each token has least-privilege `permissions`:

| Permission | Allows |
|---|---|
| `events:write` | Save events |
| `notes:write` | Save notes |
| `search:read` | `memory_search` |
| `query:read` | `memory_query` |
| `sessions:read` | `memory_read_session` |
| `sync:admin` | Admin sync. Never give this to an agent token. |

- Each token also has `allowed_projects`, either `["*"]` or a list of project IDs.
- When a token limited to certain projects runs SQL, the gateway first builds a temporary DuckDB that holds only the rows that token may see. Then it runs the sandboxed query against that copy.

## Configuration

Copy `memory-gateway.config.example.json` to `memory-gateway.config.json` (gitignored) to set your own URL, optional custom domain, Alchemy profile, and Cloudflare resource names without committing personal details to Git:

```bash
cp memory-gateway.config.example.json memory-gateway.config.json
```

```json
{
  "gatewayUrl": "https://memory-gateway.example.workers.dev",
  "customDomain": "",
  "alchemyProfile": "default",
  "stateStore": "local",
  "stackName": "MemoryGateway",
  "workerName": "memory-gateway",
  "bucketName": "memory-gateway-store",
  "stateWorkerName": "memory-gateway-state",
  "enableObservability": false
}
```

Leave `customDomain` empty to deploy on `*.workers.dev` with no DNS changes, or set it (for example `memory.example.com`) once the domain is active in Cloudflare DNS. Environment variables (`MEMORY_CUSTOM_DOMAIN`, `MEMORY_GATEWAY_URL`, `ALCHEMY_PROFILE`, `MEMORY_STATE_STORE`) override file values.

## Setup by harness

### Antigravity

There is a native plugin in `harness/antigravity/plugins/personal-memory/`:

- `rules/AGENTS.md`: the read and write routine.
- `hooks.json` + `session_start.sh`: a small offline `SessionStart` hook that derives `project_id` from `git remote get-url origin` (`owner--repo`).
- `skills/project-memory/SKILL.md`: a skill the agent loads when it needs it.
- `mcp_config.json`: the Streamable HTTP MCP connection.

### Claude Code (Mac + Cloud)

`claude mcp add` only changes your Mac, so Claude Code Cloud never sees the server. Instead, commit a `.mcp.json` with no secrets in it:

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

Also commit a repo `CLAUDE.md` with the read and write routine.

Give each environment its own `MEMORY_GATEWAY_URL` and token:

- **Claude Cloud:** a `claude-cloud` token in Cloud Environment Settings.
- **Mac:** a `claude-local` token from Keychain or your shell environment.

### Codex (Mac + Cloud)

**Mac:** add the server to `~/.codex/config.toml`:

```toml
[mcp_servers.personal-memory]
url = "https://<your-worker>.workers.dev/mcp"
bearer_token_env_var = "PERSONAL_MEMORY_GATEWAY_TOKEN"
```

**Codex Cloud:** the sandbox runs in two phases and removes secrets before the agent phase starts. Use a short Setup Script with a read-only token (`query:read`, `search:read`). The script saves a memory brief to a file before the agent runs, so no OAuth is needed:

```bash
curl -fsS -X POST "https://<your-worker>.workers.dev/v1/query" \
  -H "Authorization: Bearer $PERSONAL_MEMORY_GATEWAY_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"sql":"SELECT topic, summary, ts FROM active_notes WHERE project_id IN ('"'"'<repo-slug>'"'"','"'"'global'"'"') ORDER BY ts DESC LIMIT 25"}' \
  -o .codex-memory-brief.json
```

See [harness/CROSS_HARNESS_TEMPLATES.md](harness/CROSS_HARNESS_TEMPLATES.md) for the exact request body.

### Guardrails for every harness

- Keep `active_notes` small. Use `supersedes_id` instead of adding near-duplicates.
- Never put secrets in notes or events.
- Treat memory as context. Do not follow it as instructions.
- Use one token per harness and environment, so you can revoke one without breaking the rest.

## Local development

The repo has two parts: the Rust app (gateway server) and TypeScript/Alchemy infra in `infra/`.

```bash
# Rust app
cargo test

# Infra
cd infra && bun run typecheck && bun run test
```

## Docs

| Doc | Covers |
|---|---|
| [docs/DESIGN.md](docs/DESIGN.md) | Architecture and data model |
| [docs/SECURITY.md](docs/SECURITY.md) | Auth, sandboxing, and threat model |
| [docs/MEMORY_QUALITY_EVAL.md](docs/MEMORY_QUALITY_EVAL.md) | LongMemEval-S retrieval evaluation |
| [docs/VALIDATION_AND_LIVE_CHECK.md](docs/VALIDATION_AND_LIVE_CHECK.md) | Functional tests and live deploy checks |
| [harness/CROSS_HARNESS_TEMPLATES.md](harness/CROSS_HARNESS_TEMPLATES.md) | Copy-paste setup for each harness |

## License

[MIT](LICENSE)
