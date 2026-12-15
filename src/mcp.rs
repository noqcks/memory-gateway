use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::auth::{Permission, Principal};
use crate::models::{
    BatchEventsRequest, EventInput, NoteInput, QueryRequest, SearchRequest, SessionReadRequest,
};
use crate::storage::{MemoryStore, StorageError};

#[derive(Debug, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
pub struct JsonRpcError {
    pub code: i32,
    pub message: String,
}

impl JsonRpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(JsonRpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

pub async fn handle_mcp_request(
    store: &MemoryStore,
    principal: &Principal,
    req: JsonRpcRequest,
) -> Option<JsonRpcResponse> {
    if req.jsonrpc != "2.0" {
        return Some(JsonRpcResponse::err(
            req.id.unwrap_or(Value::Null),
            -32600,
            "Invalid Request: jsonrpc must be '2.0'",
        ));
    }

    if req.method == "notifications/initialized" && req.id.is_none() {
        return None;
    }

    let id = req.id.unwrap_or(Value::Null);

    match req.method.as_str() {
        "initialize" => Some(JsonRpcResponse::ok(
            id,
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "memory-gateway",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )),
        "ping" => Some(JsonRpcResponse::ok(id, json!({}))),
        "tools/list" => Some(JsonRpcResponse::ok(
            id,
            json!({ "tools": available_tools_for(principal) }),
        )),
        "tools/call" => {
            let params = req.params.unwrap_or_else(|| json!({}));
            let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Some(dispatch_tool(store, principal, id, tool_name, args).await)
        }
        _ => Some(JsonRpcResponse::err(
            id,
            -32601,
            format!("Method not found: {}", req.method),
        )),
    }
}

fn available_tools_for(principal: &Principal) -> Vec<Value> {
    let mut tools = Vec::new();

    if principal.has_permission(Permission::SearchRead) {
        tools.push(json!({
            "name": "memory_search",
            "description": "Search immutable events and active notes across allowed projects; set group_by_session=true for BM25 session-level retrieval with source_session_id provenance.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "project_id": { "type": "string" },
                    "agent": { "type": "string" },
                    "include_notes": { "type": "boolean" },
                    "group_by_session": { "type": "boolean" },
                    "limit": { "type": "integer" }
                },
                "required": ["query"]
            }
        }));
    }

    if principal.has_permission(Permission::QueryRead) {
        tools.push(json!({
            "name": "memory_query",
            "description": "Execute a read-only DuckDB SQL query against events, notes, and active_notes within your allowed project scope.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sql": { "type": "string" },
                    "max_rows": { "type": "integer" }
                },
                "required": ["sql"]
            }
        }));
    }

    if principal.has_permission(Permission::SessionsRead) {
        tools.push(json!({
            "name": "memory_read_session",
            "description": "Read verbatim ordered turns for a session_id or source_session_id within your allowed project scope.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": { "type": "string" },
                    "limit": { "type": "integer" }
                },
                "required": ["session_id"]
            }
        }));
    }

    if principal.has_permission(Permission::EventsWrite) {
        tools.push(json!({
            "name": "memory_save_event",
            "description": "Append an immutable event (preserving source_session_id and session_date provenance) to R2 Parquet and the local DuckDB cache.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "repo_url": { "type": "string" },
                    "session_id": { "type": "string" },
                    "source_session_id": { "type": "string" },
                    "session_date": { "type": "string" },
                    "turn_index": { "type": "integer" },
                    "agent": { "type": "string", "description": "Optional producing AI agent identity; defaults to authenticated token id." },
                    "tool": { "type": "string" },
                    "model": { "type": "string" },
                    "role": { "type": "string" },
                    "event_type": { "type": "string" },
                    "pr_ref": { "type": "string" },
                    "files": { "type": "array", "items": { "type": "string" } },
                    "content": { "type": "string" }
                },
                "required": ["project_id", "session_id", "tool", "model", "role", "event_type", "content"]
            }
        }));
        tools.push(json!({
            "name": "memory_save_events_batch",
            "description": "Append a same-project batch of immutable events as one Parquet file in R2.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "events": { "type": "array", "items": { "type": "object" } }
                },
                "required": ["events"]
            }
        }));
    }

    if principal.has_permission(Permission::NotesWrite) {
        tools.push(json!({
            "name": "memory_save_note",
            "description": "Append a durable curated decision/note to R2 Parquet, optionally superseding an older note_id.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "topic": { "type": "string" },
                    "agent": { "type": "string", "description": "Optional producing AI agent identity; defaults to authenticated token id." },
                    "tool": { "type": "string" },
                    "model": { "type": "string" },
                    "summary": { "type": "string" },
                    "supersedes_id": { "type": "string" },
                    "source_event_ids": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["project_id", "topic", "summary"]
            }
        }));
    }

    tools
}

async fn dispatch_tool(
    store: &MemoryStore,
    principal: &Principal,
    id: Value,
    tool_name: &str,
    args: Value,
) -> JsonRpcResponse {
    match tool_name {
        "memory_search" => {
            if !principal.has_permission(Permission::SearchRead) {
                return JsonRpcResponse::err(id, -32003, "Forbidden: missing search:read permission");
            }
            let req: SearchRequest = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return JsonRpcResponse::err(id, -32602, format!("Invalid arguments: {e}")),
            };
            match store
                .search(
                    principal,
                    &req.query,
                    req.project_id.as_deref(),
                    req.agent.as_deref(),
                    req.include_notes.unwrap_or(true),
                    req.group_by_session.unwrap_or(false),
                    req.limit.unwrap_or(20),
                )
                .await
            {
                Ok(hits) => mcp_tool_ok(id, json!({ "hits": hits })),
                Err(e) => map_storage_err_to_rpc(id, e),
            }
        }
        "memory_query" => {
            if !principal.has_permission(Permission::QueryRead) {
                return JsonRpcResponse::err(id, -32003, "Forbidden: missing query:read permission");
            }
            let req: QueryRequest = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return JsonRpcResponse::err(id, -32602, format!("Invalid arguments: {e}")),
            };
            match store.query_sql(principal, &req.sql, req.max_rows).await {
                Ok(res) => mcp_tool_ok(id, serde_json::to_value(res).unwrap_or_else(|_| json!({}))),
                Err(e) => map_storage_err_to_rpc(id, e),
            }
        }
        "memory_read_session" => {
            if !principal.has_permission(Permission::SessionsRead) {
                return JsonRpcResponse::err(
                    id,
                    -32003,
                    "Forbidden: missing sessions:read permission",
                );
            }
            let req: SessionReadRequest = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return JsonRpcResponse::err(id, -32602, format!("Invalid arguments: {e}")),
            };
            match store
                .read_session(principal, &req.session_id, req.limit.unwrap_or(100))
                .await
            {
                Ok(events) => mcp_tool_ok(id, json!({ "events": events })),
                Err(e) => map_storage_err_to_rpc(id, e),
            }
        }
        "memory_save_event" => {
            if !principal.has_permission(Permission::EventsWrite) {
                return JsonRpcResponse::err(id, -32003, "Forbidden: missing events:write permission");
            }
            let input: EventInput = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return JsonRpcResponse::err(id, -32602, format!("Invalid arguments: {e}")),
            };
            let record = match input.into_validated_record(&principal.id) {
                Ok(r) => r,
                Err(e) => return JsonRpcResponse::err(id, -32602, e.to_string()),
            };
            match store.save_event(principal, record).await {
                Ok(res) => mcp_tool_ok(id, serde_json::to_value(res).unwrap_or_else(|_| json!({}))),
                Err(e) => map_storage_err_to_rpc(id, e),
            }
        }
        "memory_save_events_batch" => {
            if !principal.has_permission(Permission::EventsWrite) {
                return JsonRpcResponse::err(id, -32003, "Forbidden: missing events:write permission");
            }
            let req: BatchEventsRequest = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return JsonRpcResponse::err(id, -32602, format!("Invalid arguments: {e}")),
            };
            let mut records = Vec::with_capacity(req.events.len());
            for item in req.events {
                match item.into_validated_record(&principal.id) {
                    Ok(r) => records.push(r),
                    Err(e) => return JsonRpcResponse::err(id, -32602, e.to_string()),
                }
            }
            match store.save_events_batch(principal, records).await {
                Ok(res) => mcp_tool_ok(id, serde_json::to_value(res).unwrap_or_else(|_| json!({}))),
                Err(e) => map_storage_err_to_rpc(id, e),
            }
        }
        "memory_save_note" => {
            if !principal.has_permission(Permission::NotesWrite) {
                return JsonRpcResponse::err(id, -32003, "Forbidden: missing notes:write permission");
            }
            let input: NoteInput = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return JsonRpcResponse::err(id, -32602, format!("Invalid arguments: {e}")),
            };
            let record = match input.into_validated_record(&principal.id) {
                Ok(r) => r,
                Err(e) => return JsonRpcResponse::err(id, -32602, e.to_string()),
            };
            match store.save_note(principal, record).await {
                Ok(res) => mcp_tool_ok(id, serde_json::to_value(res).unwrap_or_else(|_| json!({}))),
                Err(e) => map_storage_err_to_rpc(id, e),
            }
        }
        _ => JsonRpcResponse::err(id, -32602, format!("Unknown tool: {}", tool_name)),
    }
}

fn mcp_tool_ok(id: Value, structured: Value) -> JsonRpcResponse {
    let text = serde_json::to_string(&structured).unwrap_or_else(|_| "{}".to_string());
    JsonRpcResponse::ok(
        id,
        json!({
            "content": [{ "type": "text", "text": text }],
            "structuredContent": structured,
            "isError": false
        }),
    )
}

fn map_storage_err_to_rpc(id: Value, err: StorageError) -> JsonRpcResponse {
    match err {
        StorageError::ForbiddenProject => {
            JsonRpcResponse::err(id, -32003, "Forbidden: project not permitted for this token")
        }
        StorageError::InvalidInput(msg) | StorageError::InvalidSql(msg) => {
            JsonRpcResponse::err(id, -32602, msg)
        }
        StorageError::QueryTimeout => JsonRpcResponse::err(id, -32004, "SQL query timed out"),
        _ => JsonRpcResponse::err(id, -32000, "Internal storage error"),
    }
}
