use super::{Route, append_trace, json::JsonBody, trace_record};
use crate::{
    AppState, BashRequest, BashResponse, RuntimeError,
    bash::{CancelOnDrop, start_bash},
    identity::{Caller, RuntimeIdentity},
    namespace_gate::NamespaceLease,
};
use axum::{Extension, Json, extract::State, routing::post};
use std::{sync::Arc, time::Instant};
use tokio::sync::watch;

pub(super) fn routes() -> Vec<Route> {
    vec![("/v1/bash", post(bash_handler))]
}

pub(crate) async fn bash_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<BashRequest>,
) -> Result<Json<BashResponse>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common, caller)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let (cancel, canceled) = watch::channel(false);
    let mut caller = CancelOnDrop::new(cancel);
    // The task cleans up and writes the trace, even if the client disconnects.
    let task = run(Arc::clone(&state), req, identity, use_lease, canceled);
    let result = state
        .background_tasks
        .spawn(task)
        .await
        .map_err(|error| RuntimeError::internal("bash task failed", error))?;
    caller.disarm();
    result.map(Json)
}

/// Keeps the lease until the end, so that nobody deletes the workspace while the command uses it.
async fn run(
    state: Arc<AppState>,
    req: BashRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
    canceled: watch::Receiver<bool>,
) -> Result<BashResponse, RuntimeError> {
    let start = Instant::now();
    let last_use = &state.last_use;
    last_use.record(&state, &identity, &use_lease).await;
    let result = match start_bash(&state, &req, &identity, canceled.clone()).await {
        Ok(command) => command.finish(&state, canceled).await,
        // The client left before anything was started.
        Err(error) if *canceled.borrow() => return Err(error),
        Err(error) => Err(error),
    };
    last_use.record(&state, &identity, &use_lease).await;
    let output = result.as_ref().ok();
    let error = result.as_ref().err();
    let truncated = output.is_some_and(|output| output.truncated);
    let mut record = trace_record(&identity, "bash", start, error, truncated);
    record.exit_code = output.map(|output| output.exit_code);
    record.termination = output.map(|output| output.termination.clone());
    record.usage = output.map(|output| output.usage).unwrap_or_default();
    append_trace(&state, record, error).await;
    result
}
