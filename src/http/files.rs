use super::{Route, json::JsonBody, write_trace};
use crate::{
    AppState, CommonRequest, EditRequest, GrepRequest, ReadBytesRequest, ReadRequest, RuntimeError,
    TextResponse, WriteBytesResponse, WriteRequest,
    error::ErrorCode,
    identity::RuntimeIdentity,
    workspace_fs::{
        WRITE_BYTES_DEFAULT_MAX_BYTES, WRITE_BYTES_HARD_MAX_BYTES, edit_file, grep_files,
        open_workspace_file_stream, read_file, write_file, write_workspace_bytes_stream,
    },
};
use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, header},
    response::Response,
    routing::post,
};
use std::{sync::Arc, time::Instant};

const HEADER_NAMESPACE: &str = "x-runtime-namespace";
const HEADER_RUN_ID: &str = "x-runtime-run-id";
const HEADER_CWD: &str = "x-runtime-cwd";
const HEADER_PATH: &str = "x-runtime-path";
const HEADER_MAX_BYTES: &str = "x-runtime-max-bytes";

pub(super) fn routes() -> Vec<Route> {
    vec![
        ("/v1/read", post(read_handler)),
        ("/v1/read_bytes", post(read_bytes_handler)),
        ("/v1/write_bytes", post(write_bytes_handler)),
        ("/v1/grep", post(grep_handler)),
        ("/v1/write", post(write_handler)),
        ("/v1/edit", post(edit_handler)),
    ]
}

async fn read_bytes_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<ReadBytesRequest>,
) -> Result<Response, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let start = Instant::now();
    let result = open_workspace_file_stream(&state, &req, &identity, use_lease).await;
    write_trace(
        &state,
        &req.common,
        "read_bytes",
        start,
        result.as_ref().err(),
        None,
        false,
    )
    .await;
    result
}

async fn write_bytes_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<WriteBytesResponse>, RuntimeError> {
    let common = CommonRequest {
        namespace: required_header(&headers, HEADER_NAMESPACE)?,
        run_id: required_header(&headers, HEADER_RUN_ID)?,
        cwd: optional_header(&headers, HEADER_CWD)?.unwrap_or_else(crate::default_cwd),
    };
    let path = required_header(&headers, HEADER_PATH)?;
    let max_bytes = parse_max_bytes_header(&headers)?;
    if let Some(declared_len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        && declared_len > max_bytes
    {
        return Err(RuntimeError::new(
            ErrorCode::BodyTooLarge,
            format!(
                "write_bytes failed: content-length {declared_len} exceeds max_bytes {max_bytes}"
            ),
        ));
    }
    let identity = RuntimeIdentity::from_common(&common)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let start = Instant::now();
    let result = write_workspace_bytes_stream(
        &state, &common, &path, max_bytes, &identity, use_lease, body,
    )
    .await;
    write_trace(
        &state,
        &common,
        "write_bytes",
        start,
        result.as_ref().err(),
        None,
        false,
    )
    .await;
    result.map(Json)
}

fn required_header(headers: &HeaderMap, name: &'static str) -> Result<String, RuntimeError> {
    let value = headers
        .get(name)
        .ok_or_else(|| {
            RuntimeError::new(
                ErrorCode::InvalidArgument,
                format!("missing required header {name}"),
            )
        })?
        .to_str()
        .map_err(|_| {
            RuntimeError::new(
                ErrorCode::InvalidArgument,
                format!("header {name} must be valid UTF-8"),
            )
        })?;
    if value.trim().is_empty() {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            format!("header {name} is empty"),
        ));
    }
    Ok(value.to_string())
}

fn optional_header(
    headers: &HeaderMap,
    name: &'static str,
) -> Result<Option<String>, RuntimeError> {
    let Some(value) = headers.get(name) else {
        return Ok(None);
    };
    let text = value.to_str().map_err(|_| {
        RuntimeError::new(
            ErrorCode::InvalidArgument,
            format!("header {name} must be valid UTF-8"),
        )
    })?;
    if text.trim().is_empty() {
        Ok(None)
    } else {
        Ok(Some(text.to_string()))
    }
}

fn parse_max_bytes_header(headers: &HeaderMap) -> Result<u64, RuntimeError> {
    let Some(raw) = optional_header(headers, HEADER_MAX_BYTES)? else {
        return Ok(WRITE_BYTES_DEFAULT_MAX_BYTES);
    };
    let parsed = raw.trim().parse::<u64>().map_err(|_| {
        RuntimeError::new(
            ErrorCode::InvalidArgument,
            "x-runtime-max-bytes must be a positive integer",
        )
    })?;
    if parsed == 0 {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "max_bytes must be positive",
        ));
    }
    Ok(parsed.min(WRITE_BYTES_HARD_MAX_BYTES))
}

async fn read_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<ReadRequest>,
) -> Result<Json<TextResponse>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let start = Instant::now();
    let result = read_file(&state, &req, &identity, use_lease).await;
    let truncated = result
        .as_ref()
        .map(|response| response.truncated)
        .unwrap_or(false);
    write_trace(
        &state,
        &req.common,
        "read",
        start,
        result.as_ref().err(),
        None,
        truncated,
    )
    .await;
    result.map(Json)
}

async fn grep_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<GrepRequest>,
) -> Result<Json<TextResponse>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let start = Instant::now();
    let result = grep_files(&state, &req, &identity, use_lease).await;
    let truncated = result.as_ref().map(|r| r.truncated).unwrap_or(false);
    write_trace(
        &state,
        &req.common,
        "grep",
        start,
        result.as_ref().err(),
        None,
        truncated,
    )
    .await;
    result.map(Json)
}

async fn write_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<WriteRequest>,
) -> Result<Json<TextResponse>, RuntimeError> {
    let common = req.common.clone();
    let identity = RuntimeIdentity::from_common(&common)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let start = Instant::now();
    let result = write_file(&state, req, &identity, use_lease).await;
    write_trace(
        &state,
        &common,
        "write",
        start,
        result.as_ref().err(),
        None,
        false,
    )
    .await;
    result.map(Json)
}

async fn edit_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<EditRequest>,
) -> Result<Json<TextResponse>, RuntimeError> {
    let common = req.common.clone();
    let identity = RuntimeIdentity::from_common(&common)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let start = Instant::now();
    let result = edit_file(&state, req, &identity, use_lease).await;
    write_trace(
        &state,
        &common,
        "edit",
        start,
        result.as_ref().err(),
        None,
        false,
    )
    .await;
    result.map(Json)
}
