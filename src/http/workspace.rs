use super::{Route, json::JsonBody, write_trace};
use crate::{
    AppState, ResetRequest, ResetResponse, RuntimeError, error::ErrorCode,
    identity::RuntimeIdentity, workspace_fs::reset_namespace,
};
use axum::{Json, extract::State, routing::post};
use std::{sync::Arc, time::Instant};

pub(super) fn routes() -> Vec<Route> {
    vec![("/v1/reset", post(reset_handler))]
}

async fn reset_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<ResetRequest>,
) -> Result<Json<ResetResponse>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common)?;
    let _reset_lease = state
        .namespace_gate
        .try_acquire_reset(identity.namespace_key())
        .ok_or_else(|| RuntimeError::new(ErrorCode::NamespaceActive, "namespace is active"))?;
    let start = Instant::now();
    let result = reset_namespace(&state, &req, &identity).await;
    write_trace(
        &state,
        &req.common,
        "reset",
        start,
        result.as_ref().err(),
        None,
        false,
    )
    .await;
    result.map(Json)
}
