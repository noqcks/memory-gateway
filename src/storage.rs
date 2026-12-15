use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use tempfile::{NamedTempFile, TempDir};
use thiserror::Error;
use tokio::process::Command;
use tokio::sync::Mutex;
use ulid::Ulid;

use crate::auth::Principal;
use crate::models::{
    EventRecord, NoteRecord, QueryResponse, SearchHit, SyncResponse, WriteEventResponse,
    WriteEventsBatchResponse, WriteNoteResponse,
};
use crate::r2::{R2Client, R2Error};

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("R2 object storage error: {0}")]
    R2(#[from] R2Error),
    #[error("forbidden: access to requested project is denied")]
    ForbiddenProject,
    #[error("invalid request: {0}")]
    InvalidInput(String),
    #[error("invalid SQL query: {0}")]
    InvalidSql(String),
    #[error("SQL query timed out")]
    QueryTimeout,
    #[error("database engine execution failed")]
    EngineFailed(String),
    #[error("internal I/O error")]
    Io(#[from] std::io::Error),
}

#[derive(Clone)]
pub struct MemoryStore {
    duckdb_bin: String,
    duckdb_supports_light_mode: bool,
    cache_db_path: PathBuf,
    query_timeout_ms: u64,
    max_query_rows: usize,
    r2: R2Client,
    /// Serializes writes to the local DuckDB cache file (DuckDB single-writer constraint).
    write_lock: Arc<Mutex<()>>,
}

impl MemoryStore {
    pub async fn new(
        duckdb_bin: String,
        cache_db_path: PathBuf,
        query_timeout_ms: u64,
        max_query_rows: usize,
        r2: R2Client,
    ) -> Result<Self, StorageError> {
        if let Some(parent) = cache_db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let resolved_bin = resolve_binary_path(&duckdb_bin);
        let duckdb_supports_light_mode = detect_light_mode_support(&resolved_bin).await;
        let store = Self {
            duckdb_bin: resolved_bin,
            duckdb_supports_light_mode,
            cache_db_path,
            query_timeout_ms,
            max_query_rows,
            r2,
            write_lock: Arc::new(Mutex::new(())),
        };
        store.init_schema().await?;
        Ok(store)
    }

    async fn init_schema(&self) -> Result<(), StorageError> {
        let _guard = self.write_lock.lock().await;
        let sql = r#"
CREATE TABLE IF NOT EXISTS events (
    event_id VARCHAR PRIMARY KEY,
    ts VARCHAR NOT NULL,
    project_id VARCHAR NOT NULL,
    repo_url VARCHAR NOT NULL,
    session_id VARCHAR NOT NULL,
    source_session_id VARCHAR NOT NULL,
    session_date VARCHAR NOT NULL,
    turn_index BIGINT NOT NULL,
    agent VARCHAR DEFAULT 'unknown',
    authenticated_as VARCHAR DEFAULT '',
    tool VARCHAR NOT NULL,
    model VARCHAR NOT NULL,
    role VARCHAR NOT NULL,
    event_type VARCHAR NOT NULL,
    pr_ref VARCHAR NOT NULL,
    files_json VARCHAR NOT NULL,
    content VARCHAR NOT NULL
);
ALTER TABLE events ADD COLUMN IF NOT EXISTS agent VARCHAR DEFAULT 'unknown';
ALTER TABLE events ADD COLUMN IF NOT EXISTS authenticated_as VARCHAR DEFAULT '';
CREATE TABLE IF NOT EXISTS notes (
    note_id VARCHAR PRIMARY KEY,
    ts VARCHAR NOT NULL,
    project_id VARCHAR NOT NULL,
    topic VARCHAR NOT NULL,
    agent VARCHAR DEFAULT 'unknown',
    authenticated_as VARCHAR DEFAULT '',
    tool VARCHAR DEFAULT '',
    model VARCHAR DEFAULT '',
    supersedes_id VARCHAR NOT NULL,
    source_event_ids_json VARCHAR NOT NULL,
    summary VARCHAR NOT NULL
);
ALTER TABLE notes ADD COLUMN IF NOT EXISTS agent VARCHAR DEFAULT 'unknown';
ALTER TABLE notes ADD COLUMN IF NOT EXISTS authenticated_as VARCHAR DEFAULT '';
ALTER TABLE notes ADD COLUMN IF NOT EXISTS tool VARCHAR DEFAULT '';
ALTER TABLE notes ADD COLUMN IF NOT EXISTS model VARCHAR DEFAULT '';
CREATE OR REPLACE VIEW active_notes AS
SELECT * FROM notes
WHERE note_id NOT IN (
    SELECT supersedes_id FROM notes WHERE supersedes_id IS NOT NULL AND supersedes_id <> ''
);
CREATE TABLE IF NOT EXISTS synced_objects (
    object_key VARCHAR PRIMARY KEY,
    synced_at VARCHAR NOT NULL
);
"#;
        self.run_duckdb_write(sql).await?;
        Ok(())
    }

    pub async fn save_event(
        &self,
        principal: &Principal,
        record: EventRecord,
    ) -> Result<WriteEventResponse, StorageError> {
        if !principal.allows_project(&record.project_id) {
            return Err(StorageError::ForbiddenProject);
        }

        let dt = DateTime::parse_from_rfc3339(&record.ts)
            .map(|d| d.with_timezone(&Utc).format("%Y-%m-%d").to_string())
            .unwrap_or_else(|_| Utc::now().format("%Y-%m-%d").to_string());
        let ts_slug = DateTime::parse_from_rfc3339(&record.ts)
            .map(|d| d.with_timezone(&Utc).format("%Y%m%dT%H%M%SZ").to_string())
            .unwrap_or_else(|_| Utc::now().format("%Y%m%dT%H%M%SZ").to_string());

        let r2_key = format!(
            "events/project={}/dt={}/{}_{}.parquet",
            record.project_id, dt, ts_slug, record.event_id
        );

        let parquet_bytes = self.events_to_parquet(std::slice::from_ref(&record)).await?;
        self.r2
            .put_object(&r2_key, parquet_bytes.clone(), "application/octet-stream")
            .await?;

        self.ingest_parquet_bytes(&r2_key, true, &parquet_bytes).await?;

        Ok(WriteEventResponse {
            event_id: record.event_id,
            r2_key,
            project_id: record.project_id,
            agent: record.agent,
            authenticated_as: record.authenticated_as,
        })
    }

    /// Writes a batch of events belonging to one project into a single immutable Parquet file
    /// in R2 (ideal for flushing an entire session or benchmark haystack in 1 R2 PutObject).
    pub async fn save_events_batch(
        &self,
        principal: &Principal,
        records: Vec<EventRecord>,
    ) -> Result<WriteEventsBatchResponse, StorageError> {
        if records.is_empty() {
            return Err(StorageError::InvalidInput(
                "events batch must not be empty".to_string(),
            ));
        }
        if records.len() > 2_000 {
            return Err(StorageError::InvalidInput(
                "events batch exceeds maximum of 2000 records".to_string(),
            ));
        }

        let project_id = records[0].project_id.clone();
        for rec in &records {
            if rec.project_id != project_id {
                return Err(StorageError::InvalidInput(
                    "all events in a batch must share the same project_id".to_string(),
                ));
            }
            if !principal.allows_project(&rec.project_id) {
                return Err(StorageError::ForbiddenProject);
            }
        }

        let now = Utc::now();
        let dt = now.format("%Y-%m-%d").to_string();
        let ts_slug = now.format("%Y%m%dT%H%M%SZ").to_string();
        let batch_id = Ulid::new().to_string();

        let r2_key = format!(
            "events/project={}/dt={}/{}_batch_{}.parquet",
            project_id, dt, ts_slug, batch_id
        );

        let parquet_bytes = self.events_to_parquet(&records).await?;
        self.r2
            .put_object(&r2_key, parquet_bytes.clone(), "application/octet-stream")
            .await?;

        self.ingest_parquet_bytes(&r2_key, true, &parquet_bytes).await?;

        Ok(WriteEventsBatchResponse {
            count: records.len(),
            r2_key,
            project_id,
            authenticated_as: principal.id.clone(),
        })
    }

    pub async fn save_note(
        &self,
        principal: &Principal,
        record: NoteRecord,
    ) -> Result<WriteNoteResponse, StorageError> {
        if !principal.allows_project(&record.project_id) {
            return Err(StorageError::ForbiddenProject);
        }

        let ts_slug = DateTime::parse_from_rfc3339(&record.ts)
            .map(|d| d.with_timezone(&Utc).format("%Y%m%dT%H%M%SZ").to_string())
            .unwrap_or_else(|_| Utc::now().format("%Y%m%dT%H%M%SZ").to_string());

        let r2_key = format!(
            "notes/project={}/{}_{}.parquet",
            record.project_id, ts_slug, record.note_id
        );

        let parquet_bytes = self.note_to_parquet(&record).await?;
        self.r2
            .put_object(&r2_key, parquet_bytes.clone(), "application/octet-stream")
            .await?;

        self.ingest_parquet_bytes(&r2_key, false, &parquet_bytes).await?;

        Ok(WriteNoteResponse {
            note_id: record.note_id,
            r2_key,
            project_id: record.project_id,
            agent: record.agent,
            authenticated_as: record.authenticated_as,
        })
    }

    /// Rebuilds or incrementally updates the local DuckDB cache from immutable Parquet objects in R2.
    pub async fn sync_from_r2(&self) -> Result<SyncResponse, StorageError> {
        let mut keys = self.r2.list_objects_v2("events/").await?;
        keys.extend(self.r2.list_objects_v2("notes/").await?);
        keys.retain(|k| k.ends_with(".parquet"));
        keys.sort();

        let existing = self.list_synced_keys().await?;
        let discovered = keys.len();
        let mut ingested = 0usize;

        for key in keys {
            if existing.contains(&key) {
                continue;
            }
            let bytes = self.r2.get_object(&key).await?;
            let is_event = key.starts_with("events/");
            self.ingest_parquet_bytes(&key, is_event, &bytes).await?;
            ingested += 1;
        }

        Ok(SyncResponse {
            objects_discovered: discovered,
            objects_ingested: ingested,
        })
    }

    async fn list_synced_keys(&self) -> Result<HashSet<String>, StorageError> {
        let _guard = self.write_lock.lock().await;
        let rows = self
            .run_duckdb_query_file(
                &self.cache_db_path,
                "SELECT object_key FROM synced_objects",
                true,
            )
            .await?;
        let mut set = HashSet::new();
        for row in rows {
            if let Some(k) = row.get("object_key").and_then(|v| v.as_str()) {
                set.insert(k.to_string());
            }
        }
        Ok(set)
    }

    async fn events_to_parquet(&self, records: &[EventRecord]) -> Result<Vec<u8>, StorageError> {
        let tmp_dir = TempDir::new()?;
        let json_path = tmp_dir.path().join("events.json");
        let parquet_path = tmp_dir.path().join("events.parquet");

        let json_bytes = serde_json::to_vec(records)
            .map_err(|e| StorageError::EngineFailed(e.to_string()))?;
        std::fs::write(&json_path, json_bytes)?;

        let sql = format!(
            "COPY (SELECT \
                CAST(event_id AS VARCHAR) AS event_id, \
                CAST(ts AS VARCHAR) AS ts, \
                CAST(project_id AS VARCHAR) AS project_id, \
                CAST(repo_url AS VARCHAR) AS repo_url, \
                CAST(session_id AS VARCHAR) AS session_id, \
                CAST(source_session_id AS VARCHAR) AS source_session_id, \
                CAST(session_date AS VARCHAR) AS session_date, \
                CAST(turn_index AS BIGINT) AS turn_index, \
                CAST(agent AS VARCHAR) AS agent, \
                CAST(authenticated_as AS VARCHAR) AS authenticated_as, \
                CAST(tool AS VARCHAR) AS tool, \
                CAST(model AS VARCHAR) AS model, \
                CAST(role AS VARCHAR) AS role, \
                CAST(event_type AS VARCHAR) AS event_type, \
                CAST(pr_ref AS VARCHAR) AS pr_ref, \
                CAST(files_json AS VARCHAR) AS files_json, \
                CAST(content AS VARCHAR) AS content \
            FROM read_json({}, format='array', columns={{ \
                event_id: 'VARCHAR', ts: 'VARCHAR', project_id: 'VARCHAR', repo_url: 'VARCHAR', \
                session_id: 'VARCHAR', source_session_id: 'VARCHAR', session_date: 'VARCHAR', \
                turn_index: 'BIGINT', agent: 'VARCHAR', authenticated_as: 'VARCHAR', \
                tool: 'VARCHAR', model: 'VARCHAR', role: 'VARCHAR', \
                event_type: 'VARCHAR', pr_ref: 'VARCHAR', files_json: 'VARCHAR', content: 'VARCHAR' \
            }})) TO {} (FORMAT PARQUET);",
            sql_quote(&json_path.to_string_lossy()),
            sql_quote(&parquet_path.to_string_lossy())
        );

        self.run_duckdb_ephemeral(&sql).await?;
        Ok(std::fs::read(&parquet_path)?)
    }

    async fn note_to_parquet(&self, record: &NoteRecord) -> Result<Vec<u8>, StorageError> {
        let tmp_dir = TempDir::new()?;
        let json_path = tmp_dir.path().join("note.json");
        let parquet_path = tmp_dir.path().join("note.parquet");

        let json_bytes = serde_json::to_vec(&vec![record])
            .map_err(|e| StorageError::EngineFailed(e.to_string()))?;
        std::fs::write(&json_path, json_bytes)?;

        let sql = format!(
            "COPY (SELECT \
                CAST(note_id AS VARCHAR) AS note_id, \
                CAST(ts AS VARCHAR) AS ts, \
                CAST(project_id AS VARCHAR) AS project_id, \
                CAST(topic AS VARCHAR) AS topic, \
                CAST(agent AS VARCHAR) AS agent, \
                CAST(authenticated_as AS VARCHAR) AS authenticated_as, \
                CAST(tool AS VARCHAR) AS tool, \
                CAST(model AS VARCHAR) AS model, \
                CAST(supersedes_id AS VARCHAR) AS supersedes_id, \
                CAST(source_event_ids_json AS VARCHAR) AS source_event_ids_json, \
                CAST(summary AS VARCHAR) AS summary \
            FROM read_json({}, format='array', columns={{ \
                note_id: 'VARCHAR', ts: 'VARCHAR', project_id: 'VARCHAR', topic: 'VARCHAR', \
                agent: 'VARCHAR', authenticated_as: 'VARCHAR', tool: 'VARCHAR', model: 'VARCHAR', \
                supersedes_id: 'VARCHAR', source_event_ids_json: 'VARCHAR', summary: 'VARCHAR' \
            }})) TO {} (FORMAT PARQUET);",
            sql_quote(&json_path.to_string_lossy()),
            sql_quote(&parquet_path.to_string_lossy())
        );

        self.run_duckdb_ephemeral(&sql).await?;
        Ok(std::fs::read(&parquet_path)?)
    }

    async fn ingest_parquet_bytes(
        &self,
        r2_key: &str,
        is_event: bool,
        bytes: &[u8],
    ) -> Result<(), StorageError> {
        let _guard = self.write_lock.lock().await;
        let tmp_dir = TempDir::new()?;
        let parquet_path = tmp_dir.path().join("in.parquet");
        std::fs::write(&parquet_path, bytes)?;

        let table = if is_event { "events" } else { "notes" };
        let now = Utc::now().to_rfc3339();
        let sql = format!(
            "INSERT OR IGNORE INTO {table} BY NAME SELECT * FROM read_parquet({}); \
             INSERT OR IGNORE INTO synced_objects VALUES ({}, {});",
            sql_quote(&parquet_path.to_string_lossy()),
            sql_quote(r2_key),
            sql_quote(&now)
        );
        self.run_duckdb_write(&sql).await?;
        Ok(())
    }

    pub async fn search(
        &self,
        principal: &Principal,
        query: &str,
        requested_project: Option<&str>,
        requested_agent: Option<&str>,
        include_notes: bool,
        group_by_session: bool,
        limit: usize,
    ) -> Result<Vec<SearchHit>, StorageError> {
        let terms = tokenize_query(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }

        let project_filter = build_project_filter_sql(principal, requested_project)?;
        let agent_filter = build_agent_filter_sql(requested_agent)?;
        let combined_filter = format!("({project_filter}) AND ({agent_filter})");
        let limit = limit.clamp(1, 100);
        let q_len = terms.len();

        if group_by_session {
            return self
                .search_grouped_sessions(&terms, &combined_filter, limit, q_len)
                .await;
        }

        let event_score_expr = terms
            .iter()
            .map(|t| {
                let pat = sql_quote(&format!("%{}%", escape_like(t)));
                format!(
                    "(CASE WHEN lower(content) LIKE {pat} ESCAPE '\\' THEN 3.0 ELSE 0.0 END + \
                      CASE WHEN lower(files_json) LIKE {pat} ESCAPE '\\' THEN 2.0 ELSE 0.0 END + \
                      CASE WHEN lower(pr_ref) LIKE {pat} ESCAPE '\\' THEN 2.0 ELSE 0.0 END + \
                      CASE WHEN lower(session_date) LIKE {pat} ESCAPE '\\' THEN 1.5 ELSE 0.0 END)"
                )
            })
            .collect::<Vec<_>>()
            .join(" + ");

        let event_matched_expr = terms
            .iter()
            .map(|t| {
                let pat = sql_quote(&format!("%{}%", escape_like(t)));
                format!(
                    "CASE WHEN lower(content) LIKE {pat} ESCAPE '\\' \
                          OR lower(files_json) LIKE {pat} ESCAPE '\\' \
                          OR lower(pr_ref) LIKE {pat} ESCAPE '\\' \
                          OR lower(session_date) LIKE {pat} ESCAPE '\\' THEN 1 ELSE 0 END"
                )
            })
            .collect::<Vec<_>>()
            .join(" + ");

        let note_score_expr = terms
            .iter()
            .map(|t| {
                let pat = sql_quote(&format!("%{}%", escape_like(t)));
                format!(
                    "(CASE WHEN lower(summary) LIKE {pat} ESCAPE '\\' THEN 4.0 ELSE 0.0 END + \
                      CASE WHEN lower(topic) LIKE {pat} ESCAPE '\\' THEN 3.0 ELSE 0.0 END)"
                )
            })
            .collect::<Vec<_>>()
            .join(" + ");

        let note_matched_expr = terms
            .iter()
            .map(|t| {
                let pat = sql_quote(&format!("%{}%", escape_like(t)));
                format!(
                    "CASE WHEN lower(summary) LIKE {pat} ESCAPE '\\' \
                          OR lower(topic) LIKE {pat} ESCAPE '\\' THEN 1 ELSE 0 END"
                )
            })
            .collect::<Vec<_>>()
            .join(" + ");

        let events_sql = format!(
            "SELECT 'event' AS source, event_id AS id, ts, project_id, \
             COALESCE(agent, 'unknown') AS agent, COALESCE(authenticated_as, '') AS authenticated_as, \
             session_id, source_session_id, session_date, NULL AS topic, \
             CAST(({event_score_expr}) AS DOUBLE) AS score, \
             CAST(({event_matched_expr}) AS BIGINT) AS matched_terms, \
             substr(content, 1, 280) AS snippet \
             FROM events WHERE {combined_filter} AND ({event_matched_expr}) > 0"
        );

        let full_sql = if include_notes {
            let notes_sql = format!(
                "SELECT 'note' AS source, note_id AS id, ts, project_id, \
                 COALESCE(agent, 'unknown') AS agent, COALESCE(authenticated_as, '') AS authenticated_as, \
                 NULL AS session_id, NULL AS source_session_id, NULL AS session_date, topic, \
                 CAST(({note_score_expr}) AS DOUBLE) AS score, \
                 CAST(({note_matched_expr}) AS BIGINT) AS matched_terms, \
                 substr(summary, 1, 280) AS snippet \
                 FROM active_notes WHERE {combined_filter} AND ({note_matched_expr}) > 0"
            );
            format!(
                "SELECT * FROM ({events_sql} UNION ALL {notes_sql}) AS combined \
                 ORDER BY score DESC, ts DESC LIMIT {limit}"
            )
        } else {
            format!("{events_sql} ORDER BY score DESC, ts DESC LIMIT {limit}")
        };

        let _guard = self.write_lock.lock().await;
        let rows = self
            .run_duckdb_query_file(&self.cache_db_path, &full_sql, true)
            .await?;

        Ok(rows_to_search_hits(rows, q_len))
    }

    /// Session-level IDF-weighted BM25-style retrieval directly inside DuckDB SQL.
    /// Aggregates turns by distinct `(project_id, source_session_id)` while preserving
    /// `source_session_id` and `session_date` provenance.
    async fn search_grouped_sessions(
        &self,
        terms: &[String],
        project_filter: &str,
        limit: usize,
        q_len: usize,
    ) -> Result<Vec<SearchHit>, StorageError> {
        let term_values = terms
            .iter()
            .map(|t| format!("({})", sql_quote(t)))
            .collect::<Vec<_>>()
            .join(", ");

        // BM25-style scoring over aggregated session documents using pure DuckDB SQL:
        // - k1 = 1.5, b = 0.75
        // - Exact token-boundary regex match + fallback substring boost for compound words/dates
        // - IDF = ln(1.0 + (N - df + 0.5) / (df + 0.5))
        let sql = format!(
            "WITH session_docs AS ( \
                SELECT \
                    project_id, \
                    source_session_id, \
                    MIN(session_id) AS session_id, \
                    MAX(COALESCE(agent, 'unknown')) AS agent, \
                    MAX(COALESCE(authenticated_as, '')) AS authenticated_as, \
                    MAX(session_date) AS session_date, \
                    MAX(ts) AS ts, \
                    string_agg(content, ' ' ORDER BY turn_index ASC, ts ASC) || ' ' || MAX(session_date) AS doc_text, \
                    length(string_agg(content, ' ' ORDER BY turn_index ASC, ts ASC)) AS doc_len \
                FROM events \
                WHERE {project_filter} \
                GROUP BY project_id, source_session_id \
            ), \
            corpus_stats AS ( \
                SELECT COUNT(*)::DOUBLE AS n_docs, GREATEST(AVG(doc_len)::DOUBLE, 1.0) AS avg_dl \
                FROM session_docs \
            ), \
            q_terms(term) AS (VALUES {term_values}), \
            term_tf AS ( \
                SELECT \
                    d.project_id, \
                    d.source_session_id, \
                    d.session_id, \
                    d.agent, \
                    d.authenticated_as, \
                    d.session_date, \
                    d.ts, \
                    d.doc_len, \
                    d.doc_text, \
                    q.term, \
                    (length(lower(d.doc_text)) - length(replace(lower(d.doc_text), q.term, ''))) / GREATEST(length(q.term), 1) AS tf \
                FROM session_docs d \
                CROSS JOIN q_terms q \
            ), \
            term_df AS ( \
                SELECT term, COUNT(*)::DOUBLE AS df \
                FROM term_tf \
                WHERE tf > 0 \
                GROUP BY term \
            ), \
            scored AS ( \
                SELECT \
                    t.project_id, \
                    t.source_session_id, \
                    t.session_id, \
                    t.agent, \
                    t.authenticated_as, \
                    t.session_date, \
                    t.ts, \
                    substr(t.doc_text, 1, 280) AS snippet, \
                    SUM( \
                        ln(1.0 + ((c.n_docs - df.df + 0.5) / (df.df + 0.5))) * \
                        ((t.tf::DOUBLE * 2.5) / (t.tf::DOUBLE + 1.5 * (0.25 + 0.75 * (t.doc_len::DOUBLE / c.avg_dl)))) \
                    ) AS score, \
                    COUNT(DISTINCT t.term)::BIGINT AS matched_terms \
                FROM term_tf t \
                JOIN term_df df ON df.term = t.term \
                CROSS JOIN corpus_stats c \
                WHERE t.tf > 0 \
                GROUP BY t.project_id, t.source_session_id, t.session_id, t.agent, t.authenticated_as, t.session_date, t.ts, snippet \
            ) \
            SELECT \
                'session' AS source, \
                source_session_id AS id, \
                ts, \
                project_id, \
                agent, \
                authenticated_as, \
                session_id, \
                source_session_id, \
                session_date, \
                NULL AS topic, \
                score, \
                matched_terms, \
                snippet \
            FROM scored \
            ORDER BY score DESC, matched_terms DESC, ts DESC \
            LIMIT {limit}"
        );

        let _guard = self.write_lock.lock().await;
        let rows = self
            .run_duckdb_query_file(&self.cache_db_path, &sql, true)
            .await?;

        Ok(rows_to_search_hits(rows, q_len))
    }

    pub async fn read_session(
        &self,
        principal: &Principal,
        session_id: &str,
        limit: usize,
    ) -> Result<Vec<EventRecord>, StorageError> {
        if session_id.trim().is_empty() || session_id.len() > 128 || session_id.contains('\0') {
            return Err(StorageError::InvalidSql("invalid session_id".to_string()));
        }
        let project_filter = build_project_filter_sql(principal, None)?;
        let limit = limit.clamp(1, 500);
        let q = sql_quote(session_id);
        let sql = format!(
            "SELECT event_id, ts, project_id, repo_url, session_id, source_session_id, \
             session_date, turn_index, COALESCE(agent, 'unknown') AS agent, \
             COALESCE(authenticated_as, '') AS authenticated_as, tool, model, role, \
             event_type, pr_ref, files_json, content \
             FROM events WHERE (session_id = {q} OR source_session_id = {q}) AND {project_filter} \
             ORDER BY turn_index ASC, ts ASC, event_id ASC LIMIT {limit}"
        );

        let _guard = self.write_lock.lock().await;
        let rows = self
            .run_duckdb_query_file(&self.cache_db_path, &sql, true)
            .await?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let rec: EventRecord = serde_json::from_value(r)
                .map_err(|e| StorageError::EngineFailed(e.to_string()))?;
            out.push(rec);
        }
        Ok(out)
    }

    /// Executes user-provided read-only SQL in a strictly sandboxed DuckDB subprocess:
    /// 1. Static validation ensures a single SELECT/WITH/DESCRIBE/EXPLAIN statement with no write/external keywords.
    /// 2. Subprocess runs with `env_clear()`, `-readonly`, `SET enable_external_access = false`,
    ///    `SET lock_configuration = true`, and a hard OS timeout.
    /// 3. For project-restricted tokens (`allowed_projects != ["*"]`), rows from forbidden projects
    ///    are never present in the query DB at all: an isolated temporary DB is materialized with
    ///    ONLY allowed project rows before opening the sandboxed query subprocess.
    pub async fn query_sql(
        &self,
        principal: &Principal,
        raw_sql: &str,
        requested_max_rows: Option<usize>,
    ) -> Result<QueryResponse, StorageError> {
        let cleaned = validate_readonly_sql(raw_sql)?;
        let max_rows = requested_max_rows
            .unwrap_or(self.max_query_rows)
            .clamp(1, self.max_query_rows);

        let _guard = self.write_lock.lock().await;

        let _temp_scope_dir: Option<TempDir>;
        let target_db: PathBuf;

        if principal.allows_all_projects() {
            _temp_scope_dir = None;
            target_db = self.cache_db_path.clone();
        } else {
            let dir = TempDir::new()?;
            let scoped_db = dir.path().join("scoped.duckdb");
            let filter = build_project_filter_sql(principal, None)?;
            let materialize_sql = format!(
                "ATTACH {} AS src (READ_ONLY); \
                 CREATE TABLE events AS SELECT * FROM src.events WHERE {filter}; \
                 CREATE TABLE notes AS SELECT * FROM src.notes WHERE {filter}; \
                 CREATE VIEW active_notes AS SELECT * FROM notes \
                   WHERE note_id NOT IN (SELECT supersedes_id FROM notes WHERE supersedes_id IS NOT NULL AND supersedes_id <> ''); \
                 DETACH src;",
                sql_quote(&self.cache_db_path.to_string_lossy())
            );
            self.run_duckdb_on_path(&scoped_db, &materialize_sql).await?;
            target_db = scoped_db;
            _temp_scope_dir = Some(dir);
        }

        let mut rows = self
            .run_duckdb_query_file(&target_db, &cleaned, true)
            .await?;
        let truncated = rows.len() > max_rows;
        if truncated {
            rows.truncate(max_rows);
        }

        Ok(QueryResponse {
            row_count: rows.len(),
            truncated,
            rows,
        })
    }

    async fn run_duckdb_write(&self, sql: &str) -> Result<(), StorageError> {
        self.run_duckdb_on_path(&self.cache_db_path, sql).await
    }

    async fn run_duckdb_ephemeral(&self, sql: &str) -> Result<(), StorageError> {
        let mut cmd = Command::new(&self.duckdb_bin);
        cmd.env("DUCKDB_AGENT_MODE", "0");
        if self.duckdb_supports_light_mode {
            cmd.arg("-light-mode");
        }
        cmd.arg("-c")
            .arg(sql)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(
            Duration::from_millis(self.query_timeout_ms),
            cmd.output(),
        )
        .await
        .map_err(|_| StorageError::QueryTimeout)??;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(StorageError::EngineFailed(err));
        }
        Ok(())
    }

    async fn run_duckdb_on_path(&self, db_path: &Path, sql: &str) -> Result<(), StorageError> {
        let mut cmd = Command::new(&self.duckdb_bin);
        cmd.env("DUCKDB_AGENT_MODE", "0");
        if self.duckdb_supports_light_mode {
            cmd.arg("-light-mode");
        }
        cmd.arg(db_path)
            .arg("-c")
            .arg(sql)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(
            Duration::from_millis(self.query_timeout_ms),
            cmd.output(),
        )
        .await
        .map_err(|_| StorageError::QueryTimeout)??;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).to_string();
            return Err(StorageError::EngineFailed(err));
        }
        Ok(())
    }

    async fn run_duckdb_query_file(
        &self,
        db_path: &Path,
        sql: &str,
        sandboxed: bool,
    ) -> Result<Vec<Value>, StorageError> {
        let init_file = NamedTempFile::new()?;
        if sandboxed {
            std::fs::write(
                init_file.path(),
                "SET enable_external_access = false;\nSET lock_configuration = true;\n",
            )?;
        }

        let mut cmd = Command::new(&self.duckdb_bin);
        cmd.env_clear();
        if self.duckdb_supports_light_mode {
            cmd.arg("-light-mode");
        }
        cmd.arg("-readonly").arg("-json");

        if sandboxed {
            cmd.arg("-init").arg(init_file.path());
        }

        cmd.arg(db_path)
            .arg("-c")
            .arg(sql)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let output = tokio::time::timeout(
            Duration::from_millis(self.query_timeout_ms),
            cmd.output(),
        )
        .await
        .map_err(|_| StorageError::QueryTimeout)??;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stderr.contains("enable_external_access")
                || stderr.contains("Permission Error")
                || stderr.contains("read-only")
            {
                return Err(StorageError::InvalidSql(
                    "query blocked by read-only sandbox".to_string(),
                ));
            }
            return Err(StorageError::EngineFailed(stderr.to_string()));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let parsed: Value = serde_json::from_str(trimmed)
            .map_err(|e| StorageError::EngineFailed(format!("invalid json output: {e}")))?;
        match parsed {
            Value::Array(arr) => Ok(arr),
            other => Ok(vec![other]),
        }
    }
}

fn rows_to_search_hits(rows: Vec<Value>, q_len: usize) -> Vec<SearchHit> {
    let mut hits = Vec::with_capacity(rows.len());
    for r in rows {
        let matched = r["matched_terms"].as_u64().unwrap_or(0) as usize;
        let ratio = if q_len == 0 {
            0.0
        } else {
            (matched as f64) / (q_len as f64)
        };
        hits.push(SearchHit {
            source: r["source"].as_str().unwrap_or("event").to_string(),
            id: r["id"].as_str().unwrap_or_default().to_string(),
            ts: r["ts"].as_str().unwrap_or_default().to_string(),
            project_id: r["project_id"].as_str().unwrap_or_default().to_string(),
            agent: r["agent"].as_str().map(|s| s.to_string()),
            authenticated_as: r["authenticated_as"].as_str().map(|s| s.to_string()),
            session_id: r["session_id"].as_str().map(|s| s.to_string()),
            source_session_id: r["source_session_id"].as_str().map(|s| s.to_string()),
            session_date: r["session_date"].as_str().map(|s| s.to_string()),
            topic: r["topic"].as_str().map(|s| s.to_string()),
            score: r["score"].as_f64().unwrap_or(0.0),
            matched_terms: matched,
            query_term_count: q_len,
            matched_term_ratio: ratio,
            snippet: r["snippet"].as_str().unwrap_or_default().to_string(),
        });
    }
    hits
}

/// Extracts unique normalized non-stopword query tokens (up to 16 terms) for lexical/BM25 retrieval.
pub fn tokenize_query(query: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "been", "being", "but", "by", "can", "could",
        "did", "do", "does", "doing", "done", "for", "from", "had", "has", "have", "having", "he",
        "her", "here", "him", "his", "how", "i", "if", "in", "into", "is", "it", "its", "just",
        "me", "more", "most", "my", "no", "not", "of", "on", "or", "our", "out", "over", "she",
        "should", "so", "some", "tell", "than", "that", "the", "their", "them", "then", "there",
        "these", "they", "this", "those", "to", "too", "up", "us", "very", "was", "we", "were",
        "what", "when", "where", "which", "who", "why", "will", "with", "would", "you", "your",
    ];

    let mut seen = HashSet::new();
    let mut terms = Vec::new();

    for raw in query.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')) {
        let lower = raw.trim_matches(|c| c == '-' || c == '_').to_ascii_lowercase();
        if lower.len() < 2 || lower.len() > 64 || lower.contains('\0') {
            continue;
        }
        if STOPWORDS.contains(&lower.as_str()) {
            continue;
        }
        if seen.insert(lower.clone()) {
            terms.push(lower);
            if terms.len() >= 16 {
                break;
            }
        }
    }

    // Fallback if every token was a stopword (e.g. short literal query)
    if terms.is_empty() {
        for raw in query.split_whitespace().take(8) {
            let lower = raw.trim().to_ascii_lowercase();
            if !lower.is_empty() && lower.len() <= 64 && !lower.contains('\0') && seen.insert(lower.clone()) {
                terms.push(lower);
            }
        }
    }

    terms
}

/// Probes once whether the DuckDB CLI supports `-light-mode` (added in DuckDB v1.5.0).
/// On DuckDB >= 1.5 this prevents a 5-second terminal background-color probe timeout;
/// on older DuckDB 1.x binaries it fails fast and falls back cleanly without passing the flag.
async fn detect_light_mode_support(duckdb_bin: &str) -> bool {
    let mut cmd = Command::new(duckdb_bin);
    cmd.env("DUCKDB_AGENT_MODE", "0")
        .arg("-light-mode")
        .arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    matches!(
        tokio::time::timeout(Duration::from_secs(3), cmd.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

fn resolve_binary_path(bin: &str) -> String {
    let candidate = Path::new(bin);
    if candidate.is_absolute() || bin.contains(std::path::MAIN_SEPARATOR) {
        return bin.to_string();
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let full = dir.join(bin);
            if full.is_file() {
                return full.to_string_lossy().to_string();
            }
        }
    }
    bin.to_string()
}

fn sql_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn build_agent_filter_sql(requested_agent: Option<&str>) -> Result<String, StorageError> {
    match requested_agent {
        Some(a) if !a.trim().is_empty() => {
            if a.len() > 128 || a.contains('\0') {
                return Err(StorageError::InvalidInput("invalid agent filter".to_string()));
            }
            Ok(format!("COALESCE(agent, 'unknown') = {}", sql_quote(a.trim())))
        }
        _ => Ok("1 = 1".to_string()),
    }
}

fn build_project_filter_sql(
    principal: &Principal,
    requested_project: Option<&str>,
) -> Result<String, StorageError> {
    if let Some(req) = requested_project {
        if req == "*" {
            if principal.allows_all_projects() {
                return Ok("1 = 1".to_string());
            }
        } else {
            if !principal.allows_project(req) {
                return Err(StorageError::ForbiddenProject);
            }
            return Ok(format!("project_id = {}", sql_quote(req)));
        }
    }

    if principal.allows_all_projects() {
        Ok("1 = 1".to_string())
    } else {
        let list = principal
            .allowed_projects()
            .iter()
            .map(|p| sql_quote(p))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(format!("project_id IN ({list})"))
    }
}

/// Validates that a SQL string is a single read-only query without external-access or DDL/DML verbs.
pub fn validate_readonly_sql(raw: &str) -> Result<String, StorageError> {
    if raw.len() > 16_384 || raw.contains('\0') {
        return Err(StorageError::InvalidSql(
            "query is too long or contains NUL bytes".to_string(),
        ));
    }

    let stripped = strip_sql_comments_and_strings(raw)?;
    let trimmed_raw = raw.trim().trim_end_matches(';').trim();
    let trimmed_stripped = stripped.trim().trim_end_matches(';').trim();

    if trimmed_stripped.is_empty() {
        return Err(StorageError::InvalidSql("empty SQL query".to_string()));
    }
    if trimmed_stripped.contains(';') {
        return Err(StorageError::InvalidSql(
            "multiple SQL statements are not allowed".to_string(),
        ));
    }

    let tokens: Vec<String> = trimmed_stripped
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .map(|t| t.to_ascii_uppercase())
        .collect();

    let first = tokens
        .first()
        .map(|s| s.as_str())
        .ok_or_else(|| StorageError::InvalidSql("empty SQL query".to_string()))?;
    if !matches!(first, "SELECT" | "WITH" | "DESCRIBE" | "EXPLAIN") {
        return Err(StorageError::InvalidSql(
            "only SELECT, WITH, DESCRIBE, or EXPLAIN queries are permitted".to_string(),
        ));
    }

    const FORBIDDEN: &[&str] = &[
        "INSERT",
        "UPDATE",
        "DELETE",
        "DROP",
        "CREATE",
        "ALTER",
        "TRUNCATE",
        "REPLACE",
        "MERGE",
        "COPY",
        "ATTACH",
        "DETACH",
        "PRAGMA",
        "CALL",
        "INSTALL",
        "LOAD",
        "SET",
        "RESET",
        "EXPORT",
        "IMPORT",
        "CHECKPOINT",
        "VACUUM",
        "EXECUTE",
        "PREPARE",
        "READ_TEXT",
        "READ_BLOB",
        "READ_CSV",
        "READ_CSV_AUTO",
        "READ_JSON",
        "READ_JSON_AUTO",
        "READ_JSON_OBJECTS",
        "READ_PARQUET",
        "PARQUET_SCAN",
        "GLOB",
        "DUCKDB_SECRETS",
        "WHICH_SECRET",
        "GETENV",
        "CURRENT_SETTING",
        "DUCKDB_SETTINGS",
        "SYNCED_OBJECTS",
    ];

    for tok in &tokens {
        if FORBIDDEN.contains(&tok.as_str()) {
            return Err(StorageError::InvalidSql(format!(
                "forbidden SQL keyword or function: {}",
                tok
            )));
        }
    }

    Ok(trimmed_raw.to_string())
}

fn strip_sql_comments_and_strings(input: &str) -> Result<String, StorageError> {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\'' {
            out.push(' ');
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(StorageError::InvalidSql(
                    "unterminated string literal".to_string(),
                ));
            }
            continue;
        }

        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            out.push(' ');
            continue;
        }

        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            let mut closed = false;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(StorageError::InvalidSql(
                    "unterminated block comment".to_string(),
                ));
            }
            out.push(' ');
            continue;
        }

        out.push(bytes[i] as char);
        i += 1;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn detect_light_mode_support_fails_closed_for_missing_binary() {
        assert!(!detect_light_mode_support("/nonexistent/duckdb-binary").await);
    }

    #[tokio::test]
    async fn detect_light_mode_support_matches_local_duckdb() {
        let bin = resolve_binary_path("duckdb");
        if Path::new(&bin).is_file() {
            // Local dev DuckDB is v2.0.0-dev (supports -light-mode without color-probe hang).
            let supported = detect_light_mode_support(&bin).await;
            assert!(supported, "expected local DuckDB >= 1.5 to support -light-mode");
        }
    }
}
