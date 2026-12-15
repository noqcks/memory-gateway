use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ulid::Ulid;

#[derive(Debug, Error)]
pub enum ValidationError {
    #[error("invalid project_id: must match ^[a-z0-9][a-z0-9._-]{{0,63}}$ and contain no '..'")]
    InvalidProjectId,
    #[error("field '{0}' must be non-empty and at most {1} characters")]
    InvalidField(&'static str, usize),
    #[error("too many items in '{0}': max {1}")]
    TooManyItems(&'static str, usize),
}

/// Strictly validates project_id so it is safe for Hive-partitioned R2 object keys
/// (`events/project=<project_id>/...`) and prevents path traversal (`../`) or key injection.
pub fn validate_project_id(project_id: &str) -> Result<(), ValidationError> {
    if project_id.is_empty() || project_id.len() > 64 {
        return Err(ValidationError::InvalidProjectId);
    }
    if project_id.contains("..") {
        return Err(ValidationError::InvalidProjectId);
    }
    let bytes = project_id.as_bytes();
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return Err(ValidationError::InvalidProjectId);
    }
    if !bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
    {
        return Err(ValidationError::InvalidProjectId);
    }
    Ok(())
}

fn validate_short_field(
    name: &'static str,
    value: &str,
    max_len: usize,
) -> Result<(), ValidationError> {
    if value.trim().is_empty() || value.len() > max_len || value.contains('\0') {
        return Err(ValidationError::InvalidField(name, max_len));
    }
    Ok(())
}

fn validate_optional_short_field(
    name: &'static str,
    value: &Option<String>,
    max_len: usize,
) -> Result<String, ValidationError> {
    match value {
        Some(v) if !v.is_empty() => {
            if v.len() > max_len || v.contains('\0') {
                return Err(ValidationError::InvalidField(name, max_len));
            }
            Ok(v.clone())
        }
        _ => Ok(String::new()),
    }
}

fn resolve_agent_identity(
    supplied_agent: Option<String>,
    authenticated_principal_id: &str,
) -> Result<String, ValidationError> {
    match supplied_agent {
        Some(a) if !a.trim().is_empty() => {
            let trimmed = a.trim();
            validate_short_field("agent", trimmed, 128)?;
            Ok(trimmed.to_string())
        }
        _ => {
            validate_short_field("authenticated_as", authenticated_principal_id, 128)?;
            Ok(authenticated_principal_id.to_string())
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct EventInput {
    pub event_id: Option<String>,
    pub ts: Option<DateTime<Utc>>,
    pub project_id: String,
    #[serde(default)]
    pub repo_url: Option<String>,
    pub session_id: String,
    /// Opaque upstream source session identifier (defaults to `session_id` if omitted).
    #[serde(default)]
    pub source_session_id: Option<String>,
    /// Optional upstream session date/timestamp string (e.g. LongMemEval `haystack_dates`).
    #[serde(default)]
    pub session_date: Option<String>,
    /// Optional 0-based turn index within the source session.
    #[serde(default)]
    pub turn_index: Option<i64>,
    /// Which AI agent produced this memory (e.g. `gemini-4-neon`, `codex`, `claude-ui`).
    /// Defaults to the authenticated Bearer token's `principal.id` when omitted.
    #[serde(default)]
    pub agent: Option<String>,
    pub tool: String,
    pub model: String,
    pub role: String,
    pub event_type: String,
    #[serde(default)]
    pub pr_ref: Option<String>,
    #[serde(default)]
    pub files: Vec<String>,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventRecord {
    pub event_id: String,
    pub ts: String,
    pub project_id: String,
    pub repo_url: String,
    pub session_id: String,
    pub source_session_id: String,
    pub session_date: String,
    pub turn_index: i64,
    /// Logical AI agent that produced this memory (caller-supplied or defaulted to token id).
    pub agent: String,
    /// Server-stamped authenticated token ID (cannot be spoofed by clients).
    pub authenticated_as: String,
    pub tool: String,
    pub model: String,
    pub role: String,
    pub event_type: String,
    pub pr_ref: String,
    pub files_json: String,
    pub content: String,
}

impl EventInput {
    pub fn into_validated_record(
        self,
        authenticated_principal_id: &str,
    ) -> Result<EventRecord, ValidationError> {
        validate_project_id(&self.project_id)?;
        validate_short_field("session_id", &self.session_id, 128)?;
        let source_session_id = match self.source_session_id {
            Some(ref s) if !s.trim().is_empty() => {
                validate_short_field("source_session_id", s, 128)?;
                s.clone()
            }
            _ => self.session_id.clone(),
        };
        let session_date = validate_optional_short_field("session_date", &self.session_date, 64)?;
        let agent = resolve_agent_identity(self.agent, authenticated_principal_id)?;
        validate_short_field("tool", &self.tool, 64)?;
        validate_short_field("model", &self.model, 128)?;
        validate_short_field("role", &self.role, 64)?;
        validate_short_field("event_type", &self.event_type, 64)?;
        if self.content.is_empty() || self.content.len() > 1_000_000 {
            return Err(ValidationError::InvalidField("content", 1_000_000));
        }
        if self.files.len() > 256 {
            return Err(ValidationError::TooManyItems("files", 256));
        }
        for f in &self.files {
            if f.len() > 512 || f.contains('\0') {
                return Err(ValidationError::InvalidField("files[]", 512));
            }
        }
        let repo_url = validate_optional_short_field("repo_url", &self.repo_url, 512)?;
        let pr_ref = validate_optional_short_field("pr_ref", &self.pr_ref, 128)?;

        let event_id = match self.event_id {
            Some(id) => {
                validate_short_field("event_id", &id, 128)?;
                id
            }
            None => Ulid::new().to_string(),
        };
        let ts = self.ts.unwrap_or_else(Utc::now).to_rfc3339();
        let files_json =
            serde_json::to_string(&self.files).unwrap_or_else(|_| "[]".to_string());

        Ok(EventRecord {
            event_id,
            ts,
            project_id: self.project_id,
            repo_url,
            session_id: self.session_id,
            source_session_id,
            session_date,
            turn_index: self.turn_index.unwrap_or(0),
            agent,
            authenticated_as: authenticated_principal_id.to_string(),
            tool: self.tool,
            model: self.model,
            role: self.role,
            event_type: self.event_type,
            pr_ref,
            files_json,
            content: self.content,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct BatchEventsRequest {
    pub events: Vec<EventInput>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteEventsBatchResponse {
    pub count: usize,
    pub r2_key: String,
    pub project_id: String,
    pub authenticated_as: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NoteInput {
    pub note_id: Option<String>,
    pub ts: Option<DateTime<Utc>>,
    pub project_id: String,
    pub topic: String,
    /// Which AI agent produced this note (defaults to authenticated token's `principal.id`).
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub supersedes_id: Option<String>,
    #[serde(default)]
    pub source_event_ids: Vec<String>,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoteRecord {
    pub note_id: String,
    pub ts: String,
    pub project_id: String,
    pub topic: String,
    /// Logical AI agent that produced this note (caller-supplied or defaulted to token id).
    pub agent: String,
    /// Server-stamped authenticated token ID (cannot be spoofed by clients).
    pub authenticated_as: String,
    pub tool: String,
    pub model: String,
    pub supersedes_id: String,
    pub source_event_ids_json: String,
    pub summary: String,
}

impl NoteInput {
    pub fn into_validated_record(
        self,
        authenticated_principal_id: &str,
    ) -> Result<NoteRecord, ValidationError> {
        validate_project_id(&self.project_id)?;
        validate_short_field("topic", &self.topic, 128)?;
        let agent = resolve_agent_identity(self.agent, authenticated_principal_id)?;
        let tool = validate_optional_short_field("tool", &self.tool, 64)?;
        let model = validate_optional_short_field("model", &self.model, 128)?;
        if self.summary.trim().is_empty() || self.summary.len() > 100_000 {
            return Err(ValidationError::InvalidField("summary", 100_000));
        }
        if self.source_event_ids.len() > 128 {
            return Err(ValidationError::TooManyItems("source_event_ids", 128));
        }
        let supersedes_id =
            validate_optional_short_field("supersedes_id", &self.supersedes_id, 128)?;
        let note_id = match self.note_id {
            Some(id) => {
                validate_short_field("note_id", &id, 128)?;
                id
            }
            None => Ulid::new().to_string(),
        };
        let ts = self.ts.unwrap_or_else(Utc::now).to_rfc3339();
        let source_event_ids_json =
            serde_json::to_string(&self.source_event_ids).unwrap_or_else(|_| "[]".to_string());

        Ok(NoteRecord {
            note_id,
            ts,
            project_id: self.project_id,
            topic: self.topic,
            agent,
            authenticated_as: authenticated_principal_id.to_string(),
            tool,
            model,
            supersedes_id,
            source_event_ids_json,
            summary: self.summary,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchRequest {
    pub query: String,
    #[serde(default)]
    pub project_id: Option<String>,
    /// Optional filter to restrict hits to memories produced by a specific `agent`.
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub include_notes: Option<bool>,
    /// When `true`, aggregates event turns by distinct `source_session_id` and scores
    /// sessions with IDF-weighted lexical BM25-style ranking (preserving provenance).
    #[serde(default)]
    pub group_by_session: Option<bool>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub source: String,
    pub id: String,
    pub ts: String,
    pub project_id: String,
    pub agent: Option<String>,
    pub authenticated_as: Option<String>,
    pub session_id: Option<String>,
    pub source_session_id: Option<String>,
    pub session_date: Option<String>,
    pub topic: Option<String>,
    pub score: f64,
    pub matched_terms: usize,
    pub query_term_count: usize,
    pub matched_term_ratio: f64,
    pub snippet: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct QueryRequest {
    pub sql: String,
    #[serde(default)]
    pub max_rows: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResponse {
    pub row_count: usize,
    pub truncated: bool,
    pub rows: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SessionReadRequest {
    pub session_id: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteEventResponse {
    pub event_id: String,
    pub r2_key: String,
    pub project_id: String,
    pub agent: String,
    pub authenticated_as: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WriteNoteResponse {
    pub note_id: String,
    pub r2_key: String,
    pub project_id: String,
    pub agent: String,
    pub authenticated_as: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncResponse {
    pub objects_discovered: usize,
    pub objects_ingested: usize,
}
