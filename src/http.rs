use crate::{
    AppState, CommonRequest, RuntimeError, error::ErrorCode, identity::RuntimeIdentity,
    namespace_gate::NamespaceLease,
};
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
mod exec;
mod files;
mod json;
mod metrics;
mod skills;
mod status;
mod workspace;
mod workspaces;

pub use auth::RuntimeAuth;

pub(crate) type Route = (&'static str, MethodRouter<Arc<AppState>>);

#[derive(Debug, Serialize)]
pub(crate) struct TraceRecord {
    run_id_hash: String,
    namespace_hash: String,
    op: String,
    duration_ms: u128,
    ok: bool,
    error: String,
    code: &'static str,
    pub(crate) exit_code: Option<i32>,
    /// How a command ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) termination: Option<String>,
    /// The records of a background command have the same value. The audit of fetch uses it, too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) command_id_hash: Option<String>,
    truncated: bool,
    timestamp_ms: u128,
}

/// The endpoints that need the token.
pub(crate) fn protected_routes() -> Vec<Route> {
    [
        files::routes(),
        bash::routes(),
        exec::routes(),
        workspace::routes(),
        skills::routes(),
        status::routes(),
        metrics::routes(),
    ]
    .concat()
}

/// The endpoints that need the admin token.
pub(crate) fn admin_routes() -> Vec<Route> {
    workspaces::routes()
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
    if state.admin_token.is_some() {
        let mut admin = Router::new();
        for (path, handler) in admin_routes() {
            admin = admin.route(path, handler);
        }
        router = router.merge(
            admin
                .method_not_allowed_fallback(method_not_allowed)
                .route_layer(from_fn_with_state(state.clone(), auth::require_admin_token)),
        );
    }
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

/// Runs an operation on the files of a namespace. The operation keeps the lease as long as it
/// works. `truncated` is what the trace says about its result.
async fn run_leased<T, F>(
    state: &AppState,
    common: &CommonRequest,
    op: &str,
    truncated: fn(&T) -> bool,
    operation: impl FnOnce(RuntimeIdentity, NamespaceLease) -> F,
) -> Result<T, RuntimeError>
where
    F: Future<Output = Result<T, RuntimeError>>,
{
    let identity = RuntimeIdentity::from_common(common)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let start = Instant::now();
    state.last_use.record(state, &identity, &use_lease).await;
    let result = operation(identity.clone(), Arc::clone(&use_lease)).await;
    state.last_use.record(state, &identity, &use_lease).await;
    let error = result.as_ref().err();
    let is_truncated = result.as_ref().is_ok_and(truncated);
    let record = trace_record(common, op, start, error, is_truncated);
    append_trace(state, record, error).await;
    result
}

pub(crate) fn trace_record(
    common: &CommonRequest,
    op: &str,
    start: Instant,
    err: Option<&RuntimeError>,
    truncated: bool,
) -> TraceRecord {
    TraceRecord {
        run_id_hash: crate::hash(&common.run_id),
        namespace_hash: crate::hash(&common.namespace),
        truncated,
        ..TraceRecord::new(op, start, err)
    }
}

/// For operations that do not belong to a run. `namespace_key` is empty when they concern all
/// workspaces.
pub(crate) async fn write_workspace_trace(
    state: &AppState,
    op: &str,
    namespace_key: &str,
    start: Instant,
    err: Option<&RuntimeError>,
    truncated: bool,
) {
    append_trace(
        state,
        TraceRecord {
            namespace_hash: namespace_key.to_string(),
            truncated,
            ..TraceRecord::new(op, start, err)
        },
        err,
    )
    .await;
}

impl TraceRecord {
    fn new(op: &str, start: Instant, err: Option<&RuntimeError>) -> Self {
        Self {
            run_id_hash: String::new(),
            namespace_hash: String::new(),
            op: op.to_string(),
            duration_ms: start.elapsed().as_millis(),
            ok: err.is_none(),
            error: err.map(|e| e.message.clone()).unwrap_or_default(),
            code: err.map(|e| e.code.as_str()).unwrap_or_default(),
            exit_code: None,
            termination: None,
            command_id_hash: None,
            truncated: false,
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        }
    }
}

pub(crate) async fn append_trace(
    state: &AppState,
    record: TraceRecord,
    err: Option<&RuntimeError>,
) {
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
