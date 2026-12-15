use std::sync::Arc;

use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tower_http::limit::RequestBodyLimitLayer;
use tracing::error;

use crate::auth::{extract_bearer_token, Permission, Principal, TokenRegistry};
use crate::mcp::{handle_mcp_request, JsonRpcRequest};
use crate::models::{BatchEventsRequest, EventInput, NoteInput, QueryRequest, SearchRequest};
use crate::storage::{MemoryStore, StorageError};

#[derive(Clone)]
pub struct AppState {
    pub store: MemoryStore,
    pub tokens: Arc<TokenRegistry>,
}

pub fn build_router(state: AppState, max_body_bytes: usize) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/mcp", post(mcp_endpoint))
        .route("/v1/events", post(post_event))
        .route("/v1/events/batch", post(post_events_batch))
        .route("/v1/notes", post(post_note))
        .route("/v1/search", post(post_search))
        .route("/v1/query", post(post_query))
        .route("/v1/sessions/{session_id}", get(get_session))
        .route("/v1/sync", post(post_sync))
        .layer(RequestBodyLimitLayer::new(max_body_bytes))
        .layer(middleware::from_fn(security_headers_middleware))
        .with_state(state)
}

async fn security_headers_middleware(
    req: axum::http::Request<axum::body::Body>,
    next: Next,
) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

/// Extractor that authenticates Bearer tokens from request headers BEFORE any
/// body extractor (such as `Json<T>`) runs, ensuring unauthenticated requests
/// always fail closed with `401 Unauthorized` instead of `415`/`400`/`422`.
struct AuthenticatedPrincipal(Principal);

impl FromRequestParts<AppState> for AuthenticatedPrincipal {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let principal = authenticate_request(&parts.headers, &state.tokens)?;
        Ok(Self(principal))
    }
}

fn authenticate_request(headers: &HeaderMap, registry: &TokenRegistry) -> Result<Principal, ApiError> {
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let raw_token = extract_bearer_token(auth_header).ok_or(ApiError::Unauthorized)?;
    registry
        .authenticate(raw_token)
        .ok_or(ApiError::Unauthorized)
}

fn require_permission(principal: &Principal, perm: Permission) -> Result<(), ApiError> {
    if principal.has_permission(perm) {
        Ok(())
    } else {
        Err(ApiError::Forbidden("insufficient token scope".to_string()))
    }
}

async fn healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "service": "memory-gateway"
        })),
    )
}

async fn mcp_endpoint(
    State(state): State<AppState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(req): Json<JsonRpcRequest>,
) -> Result<Response, ApiError> {
    match handle_mcp_request(&state.store, &principal, req).await {
        Some(resp) => Ok((StatusCode::OK, Json(resp)).into_response()),
        None => Ok(StatusCode::ACCEPTED.into_response()),
    }
}

async fn post_event(
    State(state): State<AppState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(input): Json<EventInput>,
) -> Result<impl IntoResponse, ApiError> {
    require_permission(&principal, Permission::EventsWrite)?;
    let record = input
        .into_validated_record(&principal.id)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let res = state.store.save_event(&principal, record).await?;
    Ok((StatusCode::CREATED, Json(res)))
}

async fn post_events_batch(
    State(state): State<AppState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(req): Json<BatchEventsRequest>,
) -> Result<impl IntoResponse, ApiError> {
    require_permission(&principal, Permission::EventsWrite)?;
    let mut records = Vec::with_capacity(req.events.len());
    for input in req.events {
        records.push(
            input
                .into_validated_record(&principal.id)
                .map_err(|e| ApiError::BadRequest(e.to_string()))?,
        );
    }
    let res = state.store.save_events_batch(&principal, records).await?;
    Ok((StatusCode::CREATED, Json(res)))
}

async fn post_note(
    State(state): State<AppState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(input): Json<NoteInput>,
) -> Result<impl IntoResponse, ApiError> {
    require_permission(&principal, Permission::NotesWrite)?;
    let record = input
        .into_validated_record(&principal.id)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let res = state.store.save_note(&principal, record).await?;
    Ok((StatusCode::CREATED, Json(res)))
}

async fn post_search(
    State(state): State<AppState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(req): Json<SearchRequest>,
) -> Result<impl IntoResponse, ApiError> {
    require_permission(&principal, Permission::SearchRead)?;
    let hits = state
        .store
        .search(
            &principal,
            &req.query,
            req.project_id.as_deref(),
            req.agent.as_deref(),
            req.include_notes.unwrap_or(true),
            req.group_by_session.unwrap_or(false),
            req.limit.unwrap_or(20),
        )
        .await?;
    Ok((StatusCode::OK, Json(json!({ "hits": hits }))))
}

async fn post_query(
    State(state): State<AppState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Json(req): Json<QueryRequest>,
) -> Result<impl IntoResponse, ApiError> {
    require_permission(&principal, Permission::QueryRead)?;
    let res = state
        .store
        .query_sql(&principal, &req.sql, req.max_rows)
        .await?;
    Ok((StatusCode::OK, Json(res)))
}

#[derive(Debug, Deserialize)]
struct SessionQueryParams {
    limit: Option<usize>,
}

async fn get_session(
    State(state): State<AppState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
    Path(session_id): Path<String>,
    Query(params): Query<SessionQueryParams>,
) -> Result<impl IntoResponse, ApiError> {
    require_permission(&principal, Permission::SessionsRead)?;
    let events = state
        .store
        .read_session(&principal, &session_id, params.limit.unwrap_or(100))
        .await?;
    Ok((StatusCode::OK, Json(json!({ "events": events }))))
}

async fn post_sync(
    State(state): State<AppState>,
    AuthenticatedPrincipal(principal): AuthenticatedPrincipal,
) -> Result<impl IntoResponse, ApiError> {
    require_permission(&principal, Permission::SyncAdmin)?;
    let res = state.store.sync_from_r2().await?;
    Ok((StatusCode::OK, Json(res)))
}

#[derive(Debug)]
pub enum ApiError {
    Unauthorized,
    Forbidden(String),
    BadRequest(String),
    Timeout,
    Internal,
}

impl From<StorageError> for ApiError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::ForbiddenProject => {
                ApiError::Forbidden("project not permitted for this token".to_string())
            }
            StorageError::InvalidInput(msg) | StorageError::InvalidSql(msg) => {
                ApiError::BadRequest(msg)
            }
            StorageError::QueryTimeout => ApiError::Timeout,
            other => {
                error!(error = %other, "storage operation failed");
                ApiError::Internal
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".to_string()),
            ApiError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg),
            ApiError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            ApiError::Timeout => (StatusCode::GATEWAY_TIMEOUT, "query timed out".to_string()),
            ApiError::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error".to_string(),
            ),
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}
