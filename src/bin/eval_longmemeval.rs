//! Standalone local LongMemEval-S direct-retrieval evaluator.
//!
//! Runs strictly against a local temporary DuckDB cache and an in-process mock R2 server
//! (zero Cloudflare network calls, zero LLM model calls, $0 cloud spend).
//!
//! Usage:
//!   cargo run --release --bin eval_longmemeval -- --data path/to/longmemeval_s_cleaned.json [--limit N]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use tempfile::TempDir;
use tokio::net::TcpListener;

use memory_gateway::auth::{sha256_hex, Permission, TokenPolicy, TokenRegistry};
use memory_gateway::config::R2Config;
use memory_gateway::eval::{
    evaluate_question_on_store, summarize_results, AbstentionPolicy, LongMemEvalQuestion,
};
use memory_gateway::r2::R2Client;
use memory_gateway::storage::MemoryStore;

#[derive(Clone, Default)]
struct LocalMockR2 {
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
}

#[derive(Deserialize)]
struct ListQ {
    #[serde(default)]
    prefix: String,
}

async fn start_local_r2() -> String {
    let state = LocalMockR2::default();
    let app = Router::new()
        .route(
            "/{bucket}",
            get(|State(s): State<LocalMockR2>, Query(q): Query<ListQ>| async move {
                let map = s.objects.lock().unwrap();
                let mut xml = String::from("<ListBucketResult>");
                for k in map.keys() {
                    if k.starts_with(&q.prefix) {
                        xml.push_str("<Contents><Key>");
                        xml.push_str(k);
                        xml.push_str("</Key></Contents>");
                    }
                }
                xml.push_str("</ListBucketResult>");
                (StatusCode::OK, xml)
            }),
        )
        .route(
            "/{bucket}/{*key}",
            get(|State(s): State<LocalMockR2>, Path((_, k)): Path<(String, String)>| async move {
                match s.objects.lock().unwrap().get(&k).cloned() {
                    Some(b) => (StatusCode::OK, b).into_response(),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            })
            .put(
                |State(s): State<LocalMockR2>, Path((_, k)): Path<(String, String)>, body: Bytes| async move {
                    s.objects.lock().unwrap().insert(k, body.to_vec());
                    StatusCode::OK
                },
            ),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{}", addr)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let mut data_path: Option<String> = None;
    let mut limit: Option<usize> = None;
    let mut min_score = 1.0f64;
    let mut min_ratio = 0.35f64;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--data" => {
                i += 1;
                data_path = args.get(i).cloned();
            }
            "--limit" => {
                i += 1;
                limit = args.get(i).and_then(|v| v.parse().ok());
            }
            "--min-score" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|v| v.parse().ok()) {
                    min_score = v;
                }
            }
            "--min-term-ratio" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|v| v.parse().ok()) {
                    min_ratio = v;
                }
            }
            _ => {}
        }
        i += 1;
    }

    let path = data_path.ok_or(
        "usage: eval_longmemeval --data <path/to/longmemeval_s_cleaned.json> [--limit N] [--min-score F] [--min-term-ratio F]",
    )?;

    let raw = std::fs::read_to_string(&path)?;
    let mut questions: Vec<LongMemEvalQuestion> = serde_json::from_str(&raw)?;
    if let Some(n) = limit {
        questions.truncate(n);
    }

    let registry = TokenRegistry::from_policies(vec![TokenPolicy {
        id: "local-eval".to_string(),
        token_sha256: sha256_hex("dummy-local-eval-token"),
        permissions: vec![Permission::EventsWrite, Permission::SearchRead],
        allowed_projects: vec!["*".to_string()],
    }])?;
    let principal = registry.authenticate("dummy-local-eval-token").unwrap();

    let r2_endpoint = start_local_r2().await;
    let policy = AbstentionPolicy {
        min_top_score: min_score,
        min_top_term_ratio: min_ratio,
    };

    let mut records = Vec::with_capacity(questions.len());
    let mut total_batches = 0usize;

    for (idx, q) in questions.iter().enumerate() {
        // Fresh isolated DuckDB cache per question (matches LongMemEval-S per-question isolation).
        let tmp = TempDir::new()?;
        let r2 = R2Client::new(R2Config {
            endpoint: r2_endpoint.clone(),
            bucket: format!("local-eval-q{}", idx),
            region: "auto".to_string(),
            access_key_id: "DUMMY_EVAL_KEY".to_string(),
            secret_access_key: "DUMMY_EVAL_SECRET".to_string(),
        })?;
        let store = MemoryStore::new(
            std::env::var("DUCKDB_BIN").unwrap_or_else(|_| "duckdb".to_string()),
            tmp.path().join("eval.duckdb"),
            15_000,
            200,
            r2,
        )
        .await?;

        let project_id = format!("lme-q{:04}", idx);
        let (rec, batches) =
            evaluate_question_on_store(&store, &principal, &project_id, q, policy).await?;
        total_batches += batches;
        records.push(rec);
    }

    let summary = summarize_results(&records, total_batches);
    println!("{}", serde_json::to_string_pretty(&summary)?);
    Ok(())
}
