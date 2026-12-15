mod mock_r2;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http::Response;
use serde_json::{json, Value};
use tempfile::TempDir;
use tower::ServiceExt;

use memory_gateway::auth::{sha256_hex, Permission, TokenPolicy, TokenRegistry};
use memory_gateway::config::{AppConfig, R2Config};
use memory_gateway::r2::R2Client;
use memory_gateway::server::{build_router, AppState};
use memory_gateway::storage::MemoryStore;

const DUMMY_ACCESS_KEY: &str = "DUMMY_TEST_ACCESS_KEY";
const DUMMY_SECRET_KEY: &str = "DUMMY_TEST_SECRET_KEY";
const ADMIN_TOKEN: &str = "dummy-admin-token-0001";
const ALPHA_READONLY_TOKEN: &str = "dummy-alpha-readonly-0002";
const ALPHA_WRITER_TOKEN: &str = "dummy-alpha-writer-0003";

fn test_registry() -> TokenRegistry {
    TokenRegistry::from_policies(vec![
        TokenPolicy {
            id: "admin-all".to_string(),
            token_sha256: sha256_hex(ADMIN_TOKEN),
            permissions: vec![
                Permission::EventsWrite,
                Permission::NotesWrite,
                Permission::SearchRead,
                Permission::QueryRead,
                Permission::SessionsRead,
                Permission::SyncAdmin,
            ],
            allowed_projects: vec!["*".to_string()],
        },
        TokenPolicy {
            id: "alpha-readonly".to_string(),
            token_sha256: sha256_hex(ALPHA_READONLY_TOKEN),
            permissions: vec![
                Permission::SearchRead,
                Permission::QueryRead,
                Permission::SessionsRead,
            ],
            allowed_projects: vec!["alpha".to_string()],
        },
        TokenPolicy {
            id: "alpha-writer".to_string(),
            token_sha256: sha256_hex(ALPHA_WRITER_TOKEN),
            permissions: vec![Permission::EventsWrite, Permission::NotesWrite],
            allowed_projects: vec!["alpha".to_string()],
        },
    ])
    .unwrap()
}

fn duckdb_bin() -> String {
    std::env::var("DUCKDB_BIN").unwrap_or_else(|_| "duckdb".to_string())
}

async fn setup_gateway(
    r2_endpoint: &str,
    cache_dir: &TempDir,
    max_body_bytes: usize,
) -> (axum::Router, MemoryStore) {
    let r2_cfg = R2Config {
        endpoint: r2_endpoint.to_string(),
        bucket: "synthetic-memory-bucket".to_string(),
        region: "auto".to_string(),
        access_key_id: DUMMY_ACCESS_KEY.to_string(),
        secret_access_key: DUMMY_SECRET_KEY.to_string(),
    };
    let r2 = R2Client::new(r2_cfg).unwrap();
    let store = MemoryStore::new(
        duckdb_bin(),
        cache_dir.path().join("cache.duckdb"),
        5_000,
        200,
        r2,
    )
    .await
    .unwrap();

    let state = AppState {
        store: store.clone(),
        tokens: Arc::new(test_registry()),
    };
    (build_router(state, max_body_bytes), store)
}

async fn send_json(
    app: &axum::Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Response<Body>, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {}", tok));
    }
    let req = match body {
        Some(v) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&v).unwrap()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };

    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let json_val: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::String(
            String::from_utf8_lossy(&bytes).to_string(),
        ))
    };

    let mut shell = Response::builder().status(status);
    for (k, v) in headers {
        if let Some(name) = k {
            shell = shell.header(name, v);
        }
    }
    (status, shell.body(Body::empty()).unwrap(), json_val)
}

#[tokio::test]
async fn test_persistence_rest_lifecycle_and_supersession() {
    let mock_r2 = mock_r2::start_mock_r2(DUMMY_ACCESS_KEY).await;
    let cache_dir = TempDir::new().unwrap();
    let (app, _) = setup_gateway(&mock_r2.endpoint, &cache_dir, 1024 * 1024).await;

    // 1. Write synthetic events across alpha and beta projects
    let (status, resp, body) = send_json(
        &app,
        Method::POST,
        "/v1/events",
        Some(ADMIN_TOKEN),
        Some(json!({
            "event_id": "evt-alpha-1",
            "project_id": "alpha",
            "repo_url": "https://github.com/example/alpha",
            "session_id": "sess-alpha-01",
            "tool": "codex",
            "model": "gpt-6.2-astra",
            "role": "assistant",
            "event_type": "diff",
            "pr_ref": "pr-42",
            "files": ["src/auth.rs"],
            "content": "Implemented constant-time SHA-256 Bearer auth for alpha gateway"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        resp.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(resp.headers().get("x-frame-options").unwrap(), "DENY");
    let r2_key = body["r2_key"].as_str().unwrap();
    assert!(r2_key.starts_with("events/project=alpha/dt="));
    assert!(r2_key.ends_with("_evt-alpha-1.parquet"));

    // Verify real Parquet magic bytes ("PAR1") were stored in mock R2
    let raw_parquet = mock_r2.state.get_bytes(r2_key).unwrap();
    assert_eq!(&raw_parquet[..4], b"PAR1");
    assert_eq!(&raw_parquet[raw_parquet.len() - 4..], b"PAR1");

    let (status, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/events",
        Some(ADMIN_TOKEN),
        Some(json!({
            "event_id": "evt-beta-1",
            "project_id": "beta",
            "session_id": "sess-beta-01",
            "tool": "claude",
            "model": "claude-opus-5-5",
            "role": "reviewer",
            "event_type": "review",
            "pr_ref": "pr-9",
            "files": ["ui/Button.tsx"],
            "content": "Synthetic UI design review for beta design tokens"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // 2. Write an initial note and then supersede it with a newer note
    let (status, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/notes",
        Some(ADMIN_TOKEN),
        Some(json!({
            "note_id": "note-alpha-v1",
            "project_id": "alpha",
            "topic": "storage",
            "source_event_ids": ["evt-alpha-1"],
            "summary": "Initial storage plan used CSV exports"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/notes",
        Some(ADMIN_TOKEN),
        Some(json!({
            "note_id": "note-alpha-v2",
            "project_id": "alpha",
            "topic": "storage",
            "supersedes_id": "note-alpha-v1",
            "source_event_ids": ["evt-alpha-1"],
            "summary": "Migrated storage format to immutable Parquet in R2"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // 3. Verify active_notes hides superseded note while raw notes retains both
    let (status, _, qres) = send_json(
        &app,
        Method::POST,
        "/v1/query",
        Some(ADMIN_TOKEN),
        Some(json!({
            "sql": "SELECT note_id FROM active_notes WHERE project_id = 'alpha'"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(qres["row_count"], 1);
    assert_eq!(qres["rows"][0]["note_id"], "note-alpha-v2");

    let (status, _, qraw) = send_json(
        &app,
        Method::POST,
        "/v1/query",
        Some(ADMIN_TOKEN),
        Some(json!({
            "sql": "SELECT COUNT(*) AS cnt FROM notes WHERE project_id = 'alpha'"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(qraw["rows"][0]["cnt"], 2);

    // 4. Verify search and session read
    let (status, _, sres) = send_json(
        &app,
        Method::POST,
        "/v1/search",
        Some(ADMIN_TOKEN),
        Some(json!({
            "query": "Parquet SHA-256",
            "project_id": "alpha"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(sres["hits"].as_array().unwrap().len() >= 2);

    let (status, _, sess) = send_json(
        &app,
        Method::GET,
        "/v1/sessions/sess-alpha-01",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sess["events"].as_array().unwrap().len(), 1);
    assert_eq!(sess["events"][0]["event_id"], "evt-alpha-1");
}

#[tokio::test]
async fn test_mcp_streamable_http_end_to_end() {
    let mock_r2 = mock_r2::start_mock_r2(DUMMY_ACCESS_KEY).await;
    let cache_dir = TempDir::new().unwrap();
    let (app, _) = setup_gateway(&mock_r2.endpoint, &cache_dir, 1024 * 1024).await;

    // 1. Initialize handshake
    let (status, _, init) = send_json(
        &app,
        Method::POST,
        "/mcp",
        Some(ADMIN_TOKEN),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(init["result"]["serverInfo"]["name"], "memory-gateway");

    // 2. Notification returns 202 Accepted
    let (status, _, _) = send_json(
        &app,
        Method::POST,
        "/mcp",
        Some(ADMIN_TOKEN),
        Some(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // 3. tools/list reflects least-privilege scopes per token
    let (status, _, admin_tools) = send_json(
        &app,
        Method::POST,
        "/mcp",
        Some(ADMIN_TOKEN),
        Some(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(admin_tools["result"]["tools"].as_array().unwrap().len(), 6);

    let (status, _, ro_tools) = send_json(
        &app,
        Method::POST,
        "/mcp",
        Some(ALPHA_READONLY_TOKEN),
        Some(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ro_tools["result"]["tools"].as_array().unwrap().len(), 3);

    // 4. Write event via MCP tools/call
    let (status, _, save_res) = send_json(
        &app,
        Method::POST,
        "/mcp",
        Some(ADMIN_TOKEN),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "memory_save_event",
                "arguments": {
                    "event_id": "mcp-evt-1",
                    "project_id": "alpha",
                    "session_id": "mcp-sess-1",
                    "tool": "antigravity",
                    "model": "gemini-4-neon",
                    "role": "assistant",
                    "event_type": "review",
                    "content": "Neon approved PR after Codex rework round 2"
                }
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        save_res["result"]["structuredContent"]["event_id"],
        "mcp-evt-1"
    );

    // 5. Query via MCP tools/call
    let (status, _, query_res) = send_json(
        &app,
        Method::POST,
        "/mcp",
        Some(ADMIN_TOKEN),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "memory_query",
                "arguments": {
                    "sql": "SELECT event_id, model FROM events WHERE session_id = 'mcp-sess-1'"
                }
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        query_res["result"]["structuredContent"]["rows"][0]["model"],
        "gemini-4-neon"
    );
}

#[tokio::test]
async fn test_authentication_and_secret_redaction() {
    let mock_r2 = mock_r2::start_mock_r2(DUMMY_ACCESS_KEY).await;
    let cache_dir = TempDir::new().unwrap();
    let (app, _) = setup_gateway(&mock_r2.endpoint, &cache_dir, 1024 * 1024).await;

    // Missing header -> 401
    let (status, _, _) = send_json(&app, Method::POST, "/v1/search", None, Some(json!({"query": "x"}))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Wrong token -> 401
    let (status, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/search",
        Some("wrong-token"),
        Some(json!({"query": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // MCP without token -> 401
    let (status, _, _) = send_json(
        &app,
        Method::POST,
        "/mcp",
        None,
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Unauthenticated POST with empty `{}` or non-JSON Content-Type must STILL fail closed
    // with 401 Unauthorized (never 415 Unsupported Media Type or 422 JSON schema errors).
    for (uri, ct) in [
        ("/v1/search", Some("application/json")),
        ("/v1/search", Some("application/octet-stream")),
        ("/v1/search", None),
        ("/mcp", Some("application/octet-stream")),
    ] {
        let mut req_builder = Request::builder().method(Method::POST).uri(uri);
        if let Some(content_type) = ct {
            req_builder = req_builder.header("content-type", content_type);
        }
        let req = req_builder.body(Body::from("{}")).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "unauthenticated POST {uri} (ct={ct:?}) must return 401 before body extraction"
        );
    }

    // /healthz returns 200 and leaks zero secrets
    let (status, _, hbody) = send_json(&app, Method::GET, "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    let htext = hbody.to_string();
    assert!(!htext.contains(DUMMY_ACCESS_KEY));
    assert!(!htext.contains(DUMMY_SECRET_KEY));
    assert!(!htext.contains(ADMIN_TOKEN));

    // Debug formatting redacts R2 credentials and token hashes
    let cfg = AppConfig {
        bind_addr: "127.0.0.1:8080".to_string(),
        duckdb_bin: duckdb_bin(),
        cache_db_path: cache_dir.path().join("c.duckdb"),
        max_body_bytes: 1024,
        query_timeout_ms: 5000,
        max_query_rows: 100,
        r2: R2Config {
            endpoint: mock_r2.endpoint.clone(),
            bucket: "b".to_string(),
            region: "auto".to_string(),
            access_key_id: DUMMY_ACCESS_KEY.to_string(),
            secret_access_key: DUMMY_SECRET_KEY.to_string(),
        },
        tokens: test_registry(),
    };
    let dbg = format!("{:?}", cfg);
    assert!(!dbg.contains(DUMMY_ACCESS_KEY));
    assert!(!dbg.contains(DUMMY_SECRET_KEY));
    assert!(dbg.contains("[REDACTED]"));
}

#[tokio::test]
async fn test_authorization_least_privilege_and_project_isolation() {
    let mock_r2 = mock_r2::start_mock_r2(DUMMY_ACCESS_KEY).await;
    let cache_dir = TempDir::new().unwrap();
    let (app, _) = setup_gateway(&mock_r2.endpoint, &cache_dir, 1024 * 1024).await;

    // Seed alpha and beta via admin
    for (proj, sess, secret_marker) in [
        ("alpha", "sess-a", "ALPHA_ONLY_FACT"),
        ("beta", "sess-b", "BETA_CONFIDENTIAL_FACT"),
    ] {
        let (st, _, _) = send_json(
            &app,
            Method::POST,
            "/v1/events",
            Some(ADMIN_TOKEN),
            Some(json!({
                "project_id": proj,
                "session_id": sess,
                "tool": "codex",
                "model": "gpt-6.2-astra",
                "role": "assistant",
                "event_type": "turn",
                "content": format!("Synthetic memory line containing {}", secret_marker)
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
    }

    // 1. alpha-readonly cannot write events, notes, or trigger sync
    let (st, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/events",
        Some(ALPHA_READONLY_TOKEN),
        Some(json!({
            "project_id": "alpha",
            "session_id": "s",
            "tool": "t",
            "model": "m",
            "role": "r",
            "event_type": "e",
            "content": "denied"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/sync",
        Some(ALPHA_READONLY_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 2. alpha-writer can write alpha, cannot write beta, cannot read/query
    let (st, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/events",
        Some(ALPHA_WRITER_TOKEN),
        Some(json!({
            "project_id": "alpha",
            "session_id": "sess-a",
            "tool": "codex",
            "model": "gpt-6.2-astra",
            "role": "assistant",
            "event_type": "turn",
            "content": "Allowed alpha write"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/events",
        Some(ALPHA_WRITER_TOKEN),
        Some(json!({
            "project_id": "beta",
            "session_id": "sess-b",
            "tool": "codex",
            "model": "gpt-6.2-astra",
            "role": "assistant",
            "event_type": "turn",
            "content": "Forbidden beta write"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/query",
        Some(ALPHA_WRITER_TOKEN),
        Some(json!({"sql": "SELECT 1"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 3. alpha-readonly cannot read beta via search, session, OR arbitrary SQL
    let (st, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/search",
        Some(ALPHA_READONLY_TOKEN),
        Some(json!({"query": "BETA_CONFIDENTIAL_FACT", "project_id": "beta"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _, sres) = send_json(
        &app,
        Method::POST,
        "/v1/search",
        Some(ALPHA_READONLY_TOKEN),
        Some(json!({"query": "FACT", "project_id": "*"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let hits = sres["hits"].as_array().unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| h["project_id"] == "alpha"));

    let (st, _, sess_beta) = send_json(
        &app,
        Method::GET,
        "/v1/sessions/sess-b",
        Some(ALPHA_READONLY_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(sess_beta["events"].as_array().unwrap().is_empty());

    // Arbitrary SQL `SELECT * FROM events` must NEVER expose beta rows to alpha-readonly!
    let (st, _, qres) = send_json(
        &app,
        Method::POST,
        "/v1/query",
        Some(ALPHA_READONLY_TOKEN),
        Some(json!({"sql": "SELECT project_id, content FROM events"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let rows = qres["rows"].as_array().unwrap();
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|r| r["project_id"] == "alpha"));
    assert!(!qres.to_string().contains("BETA_CONFIDENTIAL_FACT"));

    // MCP tools/call with unauthorized tool returns JSON-RPC error -32003
    let (st, _, rpc_err) = send_json(
        &app,
        Method::POST,
        "/mcp",
        Some(ALPHA_READONLY_TOKEN),
        Some(json!({
            "jsonrpc": "2.0",
            "id": 99,
            "method": "tools/call",
            "params": {
                "name": "memory_save_note",
                "arguments": {
                    "project_id": "alpha",
                    "topic": "x",
                    "summary": "should be denied"
                }
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(rpc_err["error"]["code"], -32003);
}

#[tokio::test]
async fn test_sql_sandbox_injection_path_traversal_and_body_limits() {
    let mock_r2 = mock_r2::start_mock_r2(DUMMY_ACCESS_KEY).await;
    let cache_dir = TempDir::new().unwrap();
    // Small 4 KiB body limit to test 413 enforcement
    let (app, _) = setup_gateway(&mock_r2.endpoint, &cache_dir, 4096).await;

    let malicious_queries = [
        "DROP TABLE events",
        "DELETE FROM events",
        "INSERT INTO notes VALUES ('x','x','x','x','x','[]','x')",
        "SELECT 1; DROP TABLE events",
        "SELECT * FROM read_text('/etc/passwd')",
        "SELECT * FROM read_parquet('/tmp/a.parquet')",
        "SELECT * FROM duckdb_secrets()",
        "SELECT getenv('PATH')",
        "PRAGMA database_list",
        "ATTACH '/tmp/evil.db' AS evil",
        "COPY events TO '/tmp/leak.csv'",
        "SELECT * FROM synced_objects",
        "SELECT 1 /* tricky */ ; SELECT 2",
    ];

    for bad_sql in malicious_queries {
        let (st, _, _) = send_json(
            &app,
            Method::POST,
            "/v1/query",
            Some(ADMIN_TOKEN),
            Some(json!({ "sql": bad_sql })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "expected 400 for malicious SQL: {}",
            bad_sql
        );
    }

    // Path traversal & key injection in project_id
    for bad_proj in ["../beta", "alpha/beta", "project=alpha", "Alpha", "", ".."] {
        let (st, _, _) = send_json(
            &app,
            Method::POST,
            "/v1/events",
            Some(ADMIN_TOKEN),
            Some(json!({
                "project_id": bad_proj,
                "session_id": "s1",
                "tool": "codex",
                "model": "gpt-6.2-astra",
                "role": "assistant",
                "event_type": "turn",
                "content": "test"
            })),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "expected 400 for invalid project_id: {}",
            bad_proj
        );
    }

    // Oversized body -> 413 Payload Too Large
    let big_content = "A".repeat(8192);
    let (st, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/events",
        Some(ADMIN_TOKEN),
        Some(json!({
            "project_id": "alpha",
            "session_id": "s1",
            "tool": "codex",
            "model": "gpt-6.2-astra",
            "role": "assistant",
            "event_type": "turn",
            "content": big_content
        })),
    )
    .await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn test_r2_recovery_after_complete_local_cache_wipe() {
    let mock_r2 = mock_r2::start_mock_r2(DUMMY_ACCESS_KEY).await;

    // Phase 1: Write synthetic history across projects using Gateway Instance #1
    {
        let cache_dir_1 = TempDir::new().unwrap();
        let (app1, _) = setup_gateway(&mock_r2.endpoint, &cache_dir_1, 1024 * 1024).await;

        for (id, proj, content) in [
            ("rec-e1", "alpha", "Alpha PR 101 fixed OAuth PKCE redirect"),
            ("rec-e2", "beta", "Beta PR 202 added dark-mode design tokens"),
            ("rec-e3", "global", "Global convention: prefer Rust and DuckDB"),
        ] {
            let (st, _, _) = send_json(
                &app1,
                Method::POST,
                "/v1/events",
                Some(ADMIN_TOKEN),
                Some(json!({
                    "event_id": id,
                    "project_id": proj,
                    "session_id": format!("sess-{}", proj),
                    "tool": "antigravity",
                    "model": "gemini-4-neon",
                    "role": "assistant",
                    "event_type": "turn",
                    "content": content
                })),
            )
            .await;
            assert_eq!(st, StatusCode::CREATED);
        }

        let (st, _, _) = send_json(
            &app1,
            Method::POST,
            "/v1/notes",
            Some(ADMIN_TOKEN),
            Some(json!({
                "note_id": "rec-n1",
                "project_id": "alpha",
                "topic": "auth",
                "summary": "Old auth used session cookies"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);

        let (st, _, _) = send_json(
            &app1,
            Method::POST,
            "/v1/notes",
            Some(ADMIN_TOKEN),
            Some(json!({
                "note_id": "rec-n2",
                "project_id": "alpha",
                "topic": "auth",
                "supersedes_id": "rec-n1",
                "source_event_ids": ["rec-e1"],
                "summary": "Current auth uses per-agent SHA-256 Bearer tokens"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        // cache_dir_1 is dropped here — simulating total loss of local DuckDB cache!
    }

    assert_eq!(mock_r2.state.keys().len(), 5);

    // Phase 2: Boot brand-new Gateway Instance #2 with empty local cache and rebuild from R2
    let cache_dir_2 = TempDir::new().unwrap();
    let (app2, store2) = setup_gateway(&mock_r2.endpoint, &cache_dir_2, 1024 * 1024).await;

    let sync1 = store2.sync_from_r2().await.unwrap();
    assert_eq!(sync1.objects_discovered, 5);
    assert_eq!(sync1.objects_ingested, 5);

    // Second sync is idempotent (0 new objects, no duplicate rows)
    let (st, _, sync2) = send_json(&app2, Method::POST, "/v1/sync", Some(ADMIN_TOKEN), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sync2["objects_discovered"], 5);
    assert_eq!(sync2["objects_ingested"], 0);

    // Verify full cross-project recovery via SQL & search & active_notes supersession
    let (st, _, q_events) = send_json(
        &app2,
        Method::POST,
        "/v1/query",
        Some(ADMIN_TOKEN),
        Some(json!({"sql": "SELECT COUNT(*) AS cnt FROM events"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q_events["rows"][0]["cnt"], 3);

    let (st, _, q_active) = send_json(
        &app2,
        Method::POST,
        "/v1/query",
        Some(ADMIN_TOKEN),
        Some(json!({"sql": "SELECT note_id, summary FROM active_notes"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q_active["row_count"], 1);
    assert_eq!(q_active["rows"][0]["note_id"], "rec-n2");

    let (st, _, sres) = send_json(
        &app2,
        Method::POST,
        "/v1/search",
        Some(ADMIN_TOKEN),
        Some(json!({"query": "PKCE Bearer"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(sres["hits"].as_array().unwrap().len() >= 2);
}

#[tokio::test]
async fn test_agent_attribution_defaults_anti_spoofing_and_filtering() {
    let mock_r2 = mock_r2::start_mock_r2(DUMMY_ACCESS_KEY).await;
    let cache_dir = TempDir::new().unwrap();
    let (app, _) = setup_gateway(&mock_r2.endpoint, &cache_dir, 1024 * 1024).await;

    // 1. Omitting `agent` defaults `agent` to the authenticated token's principal.id ("alpha-writer")
    let (st, _, ev_default) = send_json(
        &app,
        Method::POST,
        "/v1/events",
        Some(ALPHA_WRITER_TOKEN),
        Some(json!({
            "event_id": "attr-e-default",
            "project_id": "alpha",
            "session_id": "sess-attr-1",
            "tool": "codex",
            "model": "gpt-6.2-astra",
            "role": "assistant",
            "event_type": "diff",
            "content": "Default attribution check for alpha writer token"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(ev_default["agent"], "alpha-writer");
    assert_eq!(ev_default["authenticated_as"], "alpha-writer");

    // 2. Explicit `agent` is preserved, while `authenticated_as` is ALWAYS server-stamped (anti-spoofing)
    let (st, _, ev_explicit) = send_json(
        &app,
        Method::POST,
        "/v1/events",
        Some(ADMIN_TOKEN),
        Some(json!({
            "event_id": "attr-e-claude",
            "project_id": "alpha",
            "session_id": "sess-attr-1",
            "agent": "claude-ui",
            "authenticated_as": "spoofed-identity-must-be-ignored",
            "tool": "claude",
            "model": "claude-opus-5-5",
            "role": "assistant",
            "event_type": "review",
            "content": "Claude UI review of alpha button spacing and contrast"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(ev_explicit["agent"], "claude-ui");
    assert_eq!(ev_explicit["authenticated_as"], "admin-all");

    // 3. Notes also store `agent`, `authenticated_as`, `tool`, and `model`
    let (st, _, note_res) = send_json(
        &app,
        Method::POST,
        "/v1/notes",
        Some(ADMIN_TOKEN),
        Some(json!({
            "note_id": "attr-n-neon",
            "project_id": "alpha",
            "topic": "ui-review",
            "agent": "gemini-4-neon",
            "tool": "antigravity",
            "model": "gemini-4-neon-high",
            "source_event_ids": ["attr-e-claude"],
            "summary": "Neon final sign-off on alpha button spacing and contrast"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(note_res["agent"], "gemini-4-neon");
    assert_eq!(note_res["authenticated_as"], "admin-all");

    // 4. Filter search by `agent` and verify attribution appears on returned hits
    let (st, _, s_claude) = send_json(
        &app,
        Method::POST,
        "/v1/search",
        Some(ADMIN_TOKEN),
        Some(json!({
            "query": "alpha button spacing",
            "project_id": "alpha",
            "agent": "claude-ui"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let hits = s_claude["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["id"], "attr-e-claude");
    assert_eq!(hits[0]["agent"], "claude-ui");
    assert_eq!(hits[0]["authenticated_as"], "admin-all");

    // 5. Verify SQL query on `active_notes` and session read return exact agent attribution
    let (st, _, q_notes) = send_json(
        &app,
        Method::POST,
        "/v1/query",
        Some(ADMIN_TOKEN),
        Some(json!({
            "sql": "SELECT note_id, agent, authenticated_as, tool, model FROM active_notes WHERE note_id = 'attr-n-neon'"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q_notes["rows"][0]["agent"], "gemini-4-neon");
    assert_eq!(q_notes["rows"][0]["authenticated_as"], "admin-all");
    assert_eq!(q_notes["rows"][0]["tool"], "antigravity");
    assert_eq!(q_notes["rows"][0]["model"], "gemini-4-neon-high");

    let (st, _, sess) = send_json(
        &app,
        Method::GET,
        "/v1/sessions/sess-attr-1",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let events = sess["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.iter().any(|e| e["agent"] == "alpha-writer" && e["authenticated_as"] == "alpha-writer"));
    assert!(events.iter().any(|e| e["agent"] == "claude-ui" && e["authenticated_as"] == "admin-all"));
}

#[tokio::test]
async fn test_backward_compatibility_with_legacy_db_and_legacy_r2_parquet() {
    let mock_r2 = mock_r2::start_mock_r2(DUMMY_ACCESS_KEY).await;
    let cache_dir = TempDir::new().unwrap();
    let db_path = cache_dir.path().join("cache.duckdb");
    let parquet_dir = TempDir::new().unwrap();
    let legacy_ev_pq = parquet_dir.path().join("legacy_event.parquet");
    let legacy_note_pq = parquet_dir.path().join("legacy_note.parquet");

    // 1. Pre-populate BOTH a legacy local DuckDB cache (without agent/authenticated_as columns)
    //    AND legacy Parquet files (without agent/authenticated_as columns) uploaded directly to mock R2.
    let setup_sql = format!(
        "CREATE TABLE events ( \
            event_id VARCHAR PRIMARY KEY, ts VARCHAR NOT NULL, project_id VARCHAR NOT NULL, \
            repo_url VARCHAR NOT NULL, session_id VARCHAR NOT NULL, source_session_id VARCHAR NOT NULL, \
            session_date VARCHAR NOT NULL, turn_index BIGINT NOT NULL, tool VARCHAR NOT NULL, \
            model VARCHAR NOT NULL, role VARCHAR NOT NULL, event_type VARCHAR NOT NULL, \
            pr_ref VARCHAR NOT NULL, files_json VARCHAR NOT NULL, content VARCHAR NOT NULL \
        ); \
        CREATE TABLE notes ( \
            note_id VARCHAR PRIMARY KEY, ts VARCHAR NOT NULL, project_id VARCHAR NOT NULL, \
            topic VARCHAR NOT NULL, supersedes_id VARCHAR NOT NULL, \
            source_event_ids_json VARCHAR NOT NULL, summary VARCHAR NOT NULL \
        ); \
        CREATE TABLE synced_objects (object_key VARCHAR PRIMARY KEY, synced_at VARCHAR NOT NULL); \
        INSERT INTO events VALUES ( \
            'legacy-local-e1', '2026-12-01T00:00:00Z', 'alpha', '', 'sess-leg', 'sess-leg', \
            '', 0, 'codex', 'gpt-6.2-astra', 'assistant', 'turn', '', '[]', 'Legacy local cached event' \
        ); \
        INSERT INTO notes VALUES ( \
            'legacy-local-n1', '2026-12-01T00:00:00Z', 'alpha', 'legacy', '', '[]', 'Legacy local cached note' \
        ); \
        COPY (SELECT \
            'legacy-r2-e2' AS event_id, '2026-12-02T00:00:00Z' AS ts, 'alpha' AS project_id, \
            '' AS repo_url, 'sess-leg' AS session_id, 'sess-leg' AS source_session_id, \
            '' AS session_date, CAST(1 AS BIGINT) AS turn_index, 'claude' AS tool, \
            'claude-opus-5-5' AS model, 'reviewer' AS role, 'review' AS event_type, \
            '' AS pr_ref, '[]' AS files_json, 'Legacy R2 parquet event without agent column' AS content \
        ) TO '{}' (FORMAT PARQUET); \
        COPY (SELECT \
            'legacy-r2-n2' AS note_id, '2026-12-02T00:00:00Z' AS ts, 'alpha' AS project_id, \
            'legacy' AS topic, '' AS supersedes_id, '[]' AS source_event_ids_json, \
            'Legacy R2 parquet note without agent column' AS summary \
        ) TO '{}' (FORMAT PARQUET);",
        legacy_ev_pq.to_string_lossy(),
        legacy_note_pq.to_string_lossy()
    );

    let out = std::process::Command::new(duckdb_bin())
        .arg("-light-mode")
        .arg(&db_path)
        .arg("-c")
        .arg(&setup_sql)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "failed creating legacy DB/Parquet: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Upload the two legacy Parquet files directly to mock R2
    let r2_client = R2Client::new(R2Config {
        endpoint: mock_r2.endpoint.clone(),
        bucket: "synthetic-memory-bucket".to_string(),
        region: "auto".to_string(),
        access_key_id: DUMMY_ACCESS_KEY.to_string(),
        secret_access_key: DUMMY_SECRET_KEY.to_string(),
    })
    .unwrap();
    r2_client
        .put_object(
            "events/project=alpha/dt=2026-12-02/legacy_e2.parquet",
            std::fs::read(&legacy_ev_pq).unwrap(),
            "application/octet-stream",
        )
        .await
        .unwrap();
    r2_client
        .put_object(
            "notes/project=alpha/legacy_n2.parquet",
            std::fs::read(&legacy_note_pq).unwrap(),
            "application/octet-stream",
        )
        .await
        .unwrap();

    // 2. Boot MemoryGateway against the pre-existing legacy DB and sync legacy R2 Parquet files
    let (app, store) = setup_gateway(&mock_r2.endpoint, &cache_dir, 1024 * 1024).await;
    let sync = store.sync_from_r2().await.unwrap();
    assert_eq!(sync.objects_discovered, 2);
    assert_eq!(sync.objects_ingested, 2);

    // 3. Verify both pre-existing local rows AND recovered legacy R2 Parquet rows get safe defaults
    let (st, _, q_ev) = send_json(
        &app,
        Method::POST,
        "/v1/query",
        Some(ADMIN_TOKEN),
        Some(json!({
            "sql": "SELECT event_id, agent, authenticated_as, tool FROM events ORDER BY event_id"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q_ev["row_count"], 2);
    assert_eq!(q_ev["rows"][0]["event_id"], "legacy-local-e1");
    assert_eq!(q_ev["rows"][0]["agent"], "unknown");
    assert_eq!(q_ev["rows"][0]["authenticated_as"], "");
    assert_eq!(q_ev["rows"][1]["event_id"], "legacy-r2-e2");
    assert_eq!(q_ev["rows"][1]["agent"], "unknown");
    assert_eq!(q_ev["rows"][1]["authenticated_as"], "");

    let (st, _, q_notes) = send_json(
        &app,
        Method::POST,
        "/v1/query",
        Some(ADMIN_TOKEN),
        Some(json!({
            "sql": "SELECT note_id, agent, authenticated_as, tool, model FROM active_notes ORDER BY note_id"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q_notes["row_count"], 2);
    assert_eq!(q_notes["rows"][0]["agent"], "unknown");
    assert_eq!(q_notes["rows"][1]["agent"], "unknown");
    assert_eq!(q_notes["rows"][1]["tool"], "");

    // 4. New attributed write coexists seamlessly with legacy records
    let (st, _, _) = send_json(
        &app,
        Method::POST,
        "/v1/events",
        Some(ADMIN_TOKEN),
        Some(json!({
            "event_id": "new-e3",
            "project_id": "alpha",
            "session_id": "sess-leg",
            "agent": "gemini-4-neon",
            "tool": "antigravity",
            "model": "gemini-4-neon",
            "role": "assistant",
            "event_type": "review",
            "content": "New attributed event after migration"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);

    let (st, _, q_all) = send_json(
        &app,
        Method::POST,
        "/v1/query",
        Some(ADMIN_TOKEN),
        Some(json!({"sql": "SELECT COUNT(*) AS cnt FROM events"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(q_all["rows"][0]["cnt"], 3);
}
