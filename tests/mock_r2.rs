#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

#[derive(Clone, Default)]
pub struct MockR2State {
    objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    expected_access_key: Arc<String>,
}

impl MockR2State {
    pub fn keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }

    pub fn get_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.objects.lock().unwrap().get(key).cloned()
    }
}

pub struct MockR2Server {
    pub endpoint: String,
    pub state: MockR2State,
    _handle: tokio::task::JoinHandle<()>,
}

pub async fn start_mock_r2(expected_access_key: &str) -> MockR2Server {
    let state = MockR2State {
        objects: Arc::new(Mutex::new(BTreeMap::new())),
        expected_access_key: Arc::new(expected_access_key.to_string()),
    };

    let app = Router::new()
        .route("/{bucket}", get(list_objects))
        .route("/{bucket}/{*key}", get(get_object).put(put_object))
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    MockR2Server {
        endpoint: format!("http://{}", addr),
        state,
        _handle: handle,
    }
}

fn verify_sigv4_headers(
    headers: &HeaderMap,
    expected_access_key: &str,
    body: &[u8],
) -> Result<(), StatusCode> {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?;
    let expected_prefix = format!("AWS4-HMAC-SHA256 Credential={}/", expected_access_key);
    if !auth.starts_with(&expected_prefix) || !auth.contains("Signature=") {
        return Err(StatusCode::FORBIDDEN);
    }

    let _amz_date = headers
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?;

    let body_hash = hex::encode(Sha256::digest(body));
    let header_hash = headers
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?;
    if header_hash != body_hash {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(())
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    prefix: String,
}

async fn list_objects(
    State(state): State<MockR2State>,
    Path(_bucket): Path<String>,
    Query(query): Query<ListQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(code) = verify_sigv4_headers(&headers, &state.expected_access_key, &[]) {
        return (code, String::new());
    }
    let map = state.objects.lock().unwrap();
    let mut xml = String::from(r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult>"#);
    for key in map.keys() {
        if key.starts_with(&query.prefix) {
            xml.push_str("<Contents><Key>");
            xml.push_str(&escape_xml(key));
            xml.push_str("</Key></Contents>");
        }
    }
    xml.push_str("</ListBucketResult>");
    (StatusCode::OK, xml)
}

async fn put_object(
    State(state): State<MockR2State>,
    Path((_bucket, key)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    if let Err(code) = verify_sigv4_headers(&headers, &state.expected_access_key, &body) {
        return code;
    }
    state.objects.lock().unwrap().insert(key, body.to_vec());
    StatusCode::OK
}

async fn get_object(
    State(state): State<MockR2State>,
    Path((_bucket, key)): Path<(String, String)>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if let Err(code) = verify_sigv4_headers(&headers, &state.expected_access_key, &[]) {
        return (code, Vec::new());
    }
    match state.objects.lock().unwrap().get(&key).cloned() {
        Some(bytes) => (StatusCode::OK, bytes),
        None => (StatusCode::NOT_FOUND, Vec::new()),
    }
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
