use super::{Route, status::bash_ready};
use crate::{
    AppState,
    error::ErrorCode,
    metrics::{REQUESTS, write_value},
};
use axum::{
    extract::{MatchedPath, Request, State},
    http::header,
    middleware::Next,
    response::{IntoResponse, Response},
    routing::get,
};
use std::{sync::Arc, time::Instant};

pub(super) fn routes() -> Vec<Route> {
    vec![("/metrics", get(metrics_handler))]
}

/// Counts every request, also those that are rejected before they reach a handler.
pub(super) async fn measure(
    State(state): State<Arc<AppState>>,
    path: Option<MatchedPath>,
    request: Request,
    next: Next,
) -> Response {
    let start = Instant::now();
    let response = next.run(request).await;
    // The route, not the requested path: the number of different values must stay small.
    let op = path.as_ref().map_or("unknown", |path| {
        let path = path.as_str();
        path.strip_prefix("/v1").unwrap_or(path).trim_matches('/')
    });
    let code = response
        .extensions()
        .get::<ErrorCode>()
        .map_or("ok", |code| code.as_str());
    state.metrics.increment(&REQUESTS, &[op, code]);
    state.metrics.observe_request(op, start.elapsed());
    response
}

/// Must stay cheap, because it is called every few seconds. In particular it must not walk the
/// workspaces.
async fn metrics_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let mut out = String::new();
    // Alerts use this metric, so it is missing when bash is off on purpose.
    if !state.bash_health.is_disabled() {
        write_value(
            &mut out,
            "gauge",
            "agent_runtime_bash_ready",
            "1 while commands can be executed.",
            u8::from(bash_ready(&state)),
        );
    }
    write_value(
        &mut out,
        "gauge",
        "agent_runtime_commands_active",
        "Commands that are running or being cleaned up.",
        state.bash_health.active_command_count(),
    );
    let (running, ended) = state.execs.count();
    write_value(
        &mut out,
        "gauge",
        "agent_runtime_execs_running",
        "Background commands that have not ended.",
        running,
    );
    write_value(
        &mut out,
        "gauge",
        "agent_runtime_execs_ended",
        "Background commands that have ended and whose output can still be read.",
        ended,
    );
    write_value(
        &mut out,
        "gauge",
        "agent_runtime_workspace_bytes",
        "Size of all workspaces as far as it is known.",
        state.workspace_budget.used_bytes(),
    );
    write_value(
        &mut out,
        "gauge",
        "agent_runtime_workspace_limit_bytes",
        "Quota for the size of all workspaces.",
        state.workspace_budget.max_bytes(),
    );
    write_value(
        &mut out,
        "counter",
        "agent_runtime_trace_write_failures_total",
        "Trace records that were lost because they could not be written.",
        state.trace_sink.write_failures(),
    );
    state.metrics.render(&mut out);
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out)
}
