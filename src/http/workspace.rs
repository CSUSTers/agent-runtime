use super::{Route, TraceRecord, append_trace, json::JsonBody};
use crate::{
    AppState, ResetRequest, ResetResponse, RuntimeError,
    error::ErrorCode,
    identity::{Caller, RuntimeIdentity},
    namespace_gate::ResetLease,
    workspace_fs::reset_namespace,
};
use axum::{Extension, Json, extract::State, routing::post};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// Longer than the cleanup of a command needs. All other requests of the namespace wait meanwhile.
const MAX_RESET_WAIT: Duration = Duration::from_secs(30);

pub(super) fn routes() -> Vec<Route> {
    vec![("/v1/reset", post(reset_handler))]
}

async fn reset_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<ResetRequest>,
) -> Result<Json<ResetResponse>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common, caller)?;
    let key = identity.namespace_key().to_string();
    let gate = &state.namespace_gate;
    let reset_lease = if req.stop_execs {
        gate.acquire_reset(&key, MAX_RESET_WAIT, || state.execs.stop_all(&key))
            .await
    } else {
        gate.try_acquire_reset(&key)
    };
    let run_id_hash = crate::hash(&req.common.run_id);
    remove_workspace(&state, key, reset_lease, "reset", run_id_hash).await
}

/// `reset_lease` is `None` if something uses the namespace.
pub(super) async fn remove_workspace(
    state: &Arc<AppState>,
    key: String,
    reset_lease: Option<ResetLease>,
    op: &'static str,
    run_id_hash: String,
) -> Result<Json<ResetResponse>, RuntimeError> {
    let reset_lease = reset_lease.ok_or_else(|| {
        if state.namespace_gate.is_resetting(&key) {
            RuntimeError::new(ErrorCode::ResetInProgress, "namespace is being reset")
        } else {
            RuntimeError {
                exec_ids: state.execs.running_ids(&key),
                ..RuntimeError::new(ErrorCode::NamespaceActive, "namespace is active")
            }
        }
    })?;
    // The task owns the lease until everything is removed and the trace is written, even if the
    // client disconnects. Otherwise the next request would work on half of the old files.
    let task = state.background_tasks.spawn({
        let state = state.clone();
        async move {
            let _reset_lease = reset_lease;
            let start = Instant::now();
            let result = reset_namespace(&state, &key).await;
            let error = result.as_ref().err();
            let record = TraceRecord {
                run_id_hash,
                namespace_hash: key.clone(),
                ..TraceRecord::new(op, start, error)
            };
            append_trace(&state, record, error).await;
            result.map(|removed| {
                Json(ResetResponse {
                    ok: true,
                    namespace_hash: key,
                    removed,
                })
            })
        }
    });
    task.await
        .map_err(|error| RuntimeError::internal("reset task failed", error))?
}
