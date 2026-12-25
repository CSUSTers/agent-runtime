use crate::{
    AppState, CommonRequest, RuntimeError,
    cgroup::CommandUsage,
    error::ErrorCode,
    identity::{Caller, RuntimeIdentity},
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
pub(crate) mod bash;
mod capabilities;
pub(crate) mod exec;
pub(crate) mod files;
pub(crate) mod json;
mod mcp;
mod metrics;
mod skills;
mod status;
mod tokens;
mod tools;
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
    #[serde(flatten)]
    pub(crate) usage: CommandUsage,
    /// The records of a background command have the same value. The audit of fetch uses it, too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) command_id_hash: Option<String>,
    truncated: bool,
    timestamp_ms: u128,
}

/// The endpoints for the main token and for tokens for one namespace.
pub(crate) fn namespace_routes() -> Vec<Route> {
    [
        files::routes(),
        bash::routes(),
        exec::routes(),
        tools::routes(),
        mcp::routes(),
        workspace::routes(),
        skills::routes(),
        capabilities::routes(),
    ]
    .concat()
}

/// The endpoints only for the main token.
pub(crate) fn main_token_routes() -> Vec<Route> {
    [status::routes(), metrics::routes(), tokens::routes()].concat()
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
    // `route_layer` only covers the routes of its group, and leaves unknown paths at 404.
    let mut router = group(public_routes())
        .merge(
            group(namespace_routes())
                .route_layer(from_fn_with_state(state.clone(), auth::require_token)),
        )
        .merge(
            group(main_token_routes())
                .route_layer(from_fn_with_state(state.clone(), auth::require_main_token)),
        );
    if state.admin_token.is_some() {
        router = router.merge(
            group(admin_routes())
                .route_layer(from_fn_with_state(state.clone(), auth::require_admin_token)),
        );
    }
    router
        .fallback(route_not_found)
        .layer(DefaultBodyLimit::max(state.max_json_body_bytes))
        .layer(from_fn_with_state(state.clone(), metrics::measure))
        .with_state(state)
}

fn group(routes: Vec<Route>) -> Router<Arc<AppState>> {
    routes
        .into_iter()
        .fold(Router::new(), |router, (path, handler)| {
            router.route(path, handler)
        })
        .method_not_allowed_fallback(method_not_allowed)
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
    caller: Caller,
    op: &str,
    truncated: fn(&T) -> bool,
    operation: impl FnOnce(RuntimeIdentity, NamespaceLease) -> F,
) -> Result<T, RuntimeError>
where
    F: Future<Output = Result<T, RuntimeError>>,
{
    let identity = RuntimeIdentity::from_common(common, caller)?;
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
    let record = trace_record(&identity, op, start, error, is_truncated);
    append_trace(state, record, error).await;
    result
}

pub(crate) fn trace_record(
    identity: &RuntimeIdentity,
    op: &str,
    start: Instant,
    err: Option<&RuntimeError>,
    truncated: bool,
) -> TraceRecord {
    TraceRecord {
        run_id_hash: crate::hash(identity.run_id()),
        namespace_hash: identity.namespace_key().to_string(),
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
            usage: CommandUsage::default(),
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
