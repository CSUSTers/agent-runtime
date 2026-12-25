use super::{Route, append_trace, json::JsonBody, trace_record};
use crate::{
    AppState, BashRequest, BashResponse, RuntimeError, bash::run_bash, identity::RuntimeIdentity,
};
use axum::{Json, extract::State, routing::post};
use std::{sync::Arc, time::Instant};

pub(super) fn routes() -> Vec<Route> {
    vec![("/v1/bash", post(bash_handler))]
}

async fn bash_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<BashRequest>,
) -> Result<Json<BashResponse>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let start = Instant::now();
    let last_use = &state.last_use;
    last_use.record(&state, &identity, &use_lease).await;
    let result = run_bash(&state, &req, &identity, Arc::clone(&use_lease)).await;
    last_use.record(&state, &identity, &use_lease).await;
    let output = result.as_ref().ok();
    let error = result.as_ref().err();
    let truncated = output.is_some_and(|output| output.truncated);
    let mut record = trace_record(&req.common, "bash", start, error, truncated);
    record.exit_code = output.map(|output| output.exit_code);
    record.termination = output.map(|output| output.termination.clone());
    append_trace(&state, record, error).await;
    result.map(Json)
}
