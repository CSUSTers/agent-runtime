use crate::{AppState, CommonRequest, RuntimeError, error::ErrorCode};
use axum::{
    Router, extract::DefaultBodyLimit, middleware::from_fn_with_state, routing::MethodRouter,
};
use serde::Serialize;
use std::{
    sync::Arc,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tracing::{info, warn};

mod auth;
mod bash;
mod files;
mod json;
mod metrics;
mod skills;
mod status;
mod workspace;

pub use auth::RuntimeAuth;

pub(crate) type Route = (&'static str, MethodRouter<Arc<AppState>>);

#[derive(Debug, Serialize)]
struct TraceRecord {
    run_id_hash: String,
    namespace_hash: String,
    op: String,
    duration_ms: u128,
    ok: bool,
    error: String,
    code: &'static str,
    exit_code: Option<i32>,
    /// How a command ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    termination: Option<String>,
    truncated: bool,
    timestamp_ms: u128,
}

/// The endpoints that need the token.
pub(crate) fn protected_routes() -> Vec<Route> {
    [
        files::routes(),
        bash::routes(),
        workspace::routes(),
        skills::routes(),
        status::routes(),
        metrics::routes(),
    ]
    .concat()
}

/// The endpoints that anybody can use. They must be cheap and must not tell anything about the
/// host.
pub(crate) fn public_routes() -> Vec<Route> {
    status::public_routes()
}

pub(crate) fn app(state: AppState) -> Router {
    let state = Arc::new(state);
    let mut router = Router::new();
    for (path, handler) in protected_routes() {
        router = router.route(path, handler);
    }
    // `route_layer` only covers the routes added so far, and leaves unknown paths at 404.
    router = router
        .method_not_allowed_fallback(method_not_allowed)
        .route_layer(from_fn_with_state(state.clone(), auth::require_token));
    for (path, handler) in public_routes() {
        router = router.route(path, handler);
    }
    router
        .method_not_allowed_fallback(method_not_allowed)
        .fallback(route_not_found)
        .layer(DefaultBodyLimit::max(state.max_json_body_bytes))
        .layer(from_fn_with_state(state.clone(), metrics::measure))
        .with_state(state)
}

async fn route_not_found() -> RuntimeError {
    RuntimeError::new(ErrorCode::RouteNotFound, "endpoint does not exist")
}

async fn method_not_allowed() -> RuntimeError {
    RuntimeError::new(
        ErrorCode::MethodNotAllowed,
        "endpoint does not support this method",
    )
}

async fn write_trace(
    state: &AppState,
    common: &CommonRequest,
    op: &str,
    start: Instant,
    err: Option<&RuntimeError>,
    exit_code: Option<i32>,
    truncated: bool,
) {
    let mut record = trace_record(common, op, start, err, truncated);
    record.exit_code = exit_code;
    append_trace(state, record, err).await;
}

fn trace_record(
    common: &CommonRequest,
    op: &str,
    start: Instant,
    err: Option<&RuntimeError>,
    truncated: bool,
) -> TraceRecord {
    TraceRecord {
        run_id_hash: crate::hash(&common.run_id),
        namespace_hash: crate::hash(&common.namespace),
        op: op.to_string(),
        duration_ms: start.elapsed().as_millis(),
        ok: err.is_none(),
        error: err.map(|e| e.message.clone()).unwrap_or_default(),
        code: err.map(|e| e.code.as_str()).unwrap_or_default(),
        exit_code: None,
        termination: None,
        truncated,
        timestamp_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    }
}

async fn append_trace(state: &AppState, record: TraceRecord, err: Option<&RuntimeError>) {
    if let Some(err) = err {
        warn!(run_id_hash = %record.run_id_hash, op = %record.op, code = record.code, error = %record.error, source = err.source.as_deref(), "runtime operation failed");
    } else if let Some(termination) = record.termination.as_ref().filter(|end| *end != "exited") {
        warn!(run_id_hash = %record.run_id_hash, op = %record.op, duration_ms = record.duration_ms, %termination, "command did not exit by itself");
    } else {
        info!(run_id_hash = %record.run_id_hash, op = %record.op, duration_ms = record.duration_ms, "runtime operation completed");
    }
    let Ok(line) = serde_json::to_vec(&record) else {
        return;
    };
    let _ = state.trace_sink.append_record(line).await;
}
