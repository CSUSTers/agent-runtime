//! The endpoints for all workspaces. They have their own token.
use super::{Route, json::JsonBody, workspace::remove_workspace, write_workspace_trace};
use crate::{
    AppState, ResetResponse, RuntimeError,
    error::ErrorCode,
    identity::{is_storage_key, selected_namespace_key},
    workspaces::{WorkspaceInfo, export_workspace, list_workspaces},
};
use axum::{Json, body::Body, extract::State, response::Response, routing::post};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Instant};

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 1000;

pub(super) fn routes() -> Vec<Route> {
    vec![
        ("/v1/workspaces/list", post(list_handler)),
        ("/v1/workspaces/delete", post(delete_handler)),
        ("/v1/workspaces/export", post(export_handler)),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListRequest {
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    namespace_hash: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    usage: bool,
}

#[derive(Serialize)]
struct ListResponse {
    ok: bool,
    workspaces: Vec<WorkspaceInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceRequest {
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    namespace_hash: Option<String>,
}

impl WorkspaceRequest {
    fn key(self) -> Result<String, RuntimeError> {
        selected_namespace_key(self.namespace, self.namespace_hash)?.ok_or_else(|| {
            RuntimeError::new(
                ErrorCode::InvalidArgument,
                "namespace or namespace_hash is required",
            )
        })
    }
}

async fn list_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<ListRequest>,
) -> Result<Json<ListResponse>, RuntimeError> {
    let invalid = |message| RuntimeError::new(ErrorCode::InvalidArgument, message);
    let only = selected_namespace_key(req.namespace, req.namespace_hash)?;
    let limit = req.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    if limit == 0 {
        return Err(invalid("limit must be positive"));
    }
    if req
        .cursor
        .as_ref()
        .is_some_and(|cursor| !is_storage_key(cursor))
    {
        return Err(invalid("cursor is invalid"));
    }
    let start = Instant::now();
    let result = list_workspaces(&state, only, req.cursor, limit, req.usage).await;
    let has_more = result.as_ref().is_ok_and(|(_, next)| next.is_some());
    let error = result.as_ref().err();
    write_workspace_trace(&state, "list_workspaces", "", start, error, has_more).await;
    let (workspaces, next_cursor) = result?;
    Ok(Json(ListResponse {
        ok: true,
        workspaces,
        next_cursor,
    }))
}

async fn delete_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<WorkspaceRequest>,
) -> Result<Json<ResetResponse>, RuntimeError> {
    let key = req.key()?;
    let reset_lease = state.namespace_gate.try_acquire_reset(&key);
    remove_workspace(&state, key, reset_lease, "delete_workspace", String::new()).await
}

async fn export_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<WorkspaceRequest>,
) -> Result<Response<Body>, RuntimeError> {
    let key = req.key()?;
    let use_lease = state.namespace_gate.acquire_use(&key).await;
    export_workspace(&state, key, use_lease).await
}
