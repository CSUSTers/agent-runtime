use super::{Route, append_trace, json::JsonBody, trace_record};
use crate::{
    AppState, BashRequest, CommonRequest, RuntimeError,
    background::{ExecStatus, ListedExec, StdinResponse},
    error::ErrorCode,
    exec::{OutputCursor, OutputStream},
    identity::RuntimeIdentity,
    runtime_env,
};
use axum::{Json, extract::State, routing::post};
use data_encoding::BASE64;
use serde::{Deserialize, Serialize};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_WAIT_MS: u64 = 30_000;
const DEFAULT_STDIN_WAIT_MS: u64 = 5000;

pub(super) fn routes() -> Vec<Route> {
    vec![
        ("/v1/exec", post(create_handler)),
        ("/v1/exec/output", post(output_handler)),
        ("/v1/exec/stdin", post(stdin_handler)),
        ("/v1/exec/stop", post(stop_handler)),
        ("/v1/exec/list", post(list_handler)),
    ]
}

/// The fields of [`BashRequest`] and `stdin`. They are repeated, because errors in flattened fields
/// do not tell which field is wrong.
#[derive(Deserialize)]
struct CreateRequest {
    #[serde(flatten)]
    common: CommonRequest,
    command: String,
    #[serde(default)]
    timeout: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    bash_env_version: Option<u32>,
    #[serde(default)]
    env: runtime_env::ApplicationEnv,
    #[serde(default, deserialize_with = "runtime_env::deserialize_skill_layers")]
    skill_env: Vec<runtime_env::SkillEnvLayer>,
    #[serde(default)]
    fetch_policy: Option<String>,
    #[serde(default)]
    stdin: bool,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Encoding {
    #[default]
    Text,
    Base64,
}

#[derive(Deserialize)]
struct OutputRequest {
    #[serde(flatten)]
    common: CommonRequest,
    exec_id: String,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    wait_ms: Option<u64>,
    #[serde(default)]
    encoding: Encoding,
}

#[derive(Serialize)]
struct OutputResponse {
    #[serde(flatten)]
    status: ExecStatus,
    chunks: Vec<Chunk>,
    next_cursor: String,
    dropped_bytes: u64,
}

#[derive(Serialize)]
struct Chunk {
    stream: OutputStream,
    data: String,
}

#[derive(Deserialize)]
struct StdinRequest {
    #[serde(flatten)]
    common: CommonRequest,
    exec_id: String,
    #[serde(default)]
    data: String,
    #[serde(default)]
    encoding: Encoding,
    #[serde(default)]
    eof: bool,
    #[serde(default)]
    wait_ms: Option<u64>,
}

#[derive(Deserialize)]
struct StopRequest {
    #[serde(flatten)]
    common: CommonRequest,
    exec_id: String,
}

#[derive(Serialize)]
struct ListResponse {
    execs: Vec<ListedExec>,
}

async fn create_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<CreateRequest>,
) -> Result<Json<ExecStatus>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common)?;
    let use_lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let start = Instant::now();
    let command = BashRequest {
        common: req.common.clone(),
        command: req.command,
        timeout: req.timeout,
        timeout_ms: req.timeout_ms,
        bash_env_version: req.bash_env_version,
        env: req.env,
        skill_env: req.skill_env,
        fetch_policy: req.fetch_policy,
    };
    let last_use = &state.last_use;
    last_use.record(&state, &identity, &use_lease).await;
    let result = state
        .execs
        .create(
            &state,
            command,
            req.stdin,
            identity.clone(),
            Arc::clone(&use_lease),
        )
        .await;
    // The command may have created the workspace.
    last_use.record(&state, &identity, &use_lease).await;
    drop(use_lease);
    let error = result.as_ref().err();
    let mut record = trace_record(&req.common, "exec", start, error, false);
    record.command_id_hash = result
        .as_ref()
        .ok()
        .map(|status| crate::hash(&status.exec_id));
    append_trace(&state, record, error).await;
    result.map(Json)
}

async fn output_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<OutputRequest>,
) -> Result<Json<OutputResponse>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common)?;
    let cursor = match &req.cursor {
        None => OutputCursor::default(),
        Some(cursor) => OutputCursor::parse(cursor).ok_or_else(|| {
            RuntimeError::new(
                ErrorCode::InvalidArgument,
                "cursor must be a next_cursor of this exec",
            )
        })?,
    };
    let exec = state.execs.get(&req.exec_id, identity.namespace_key())?;
    let is_text = matches!(req.encoding, Encoding::Text);
    let wait = wait_time(req.wait_ms, 0);
    let (status, output) = exec.read_output(cursor, is_text, wait).await?;
    let chunks = output.chunks.into_iter();
    Ok(Json(OutputResponse {
        status,
        chunks: chunks
            .map(|(stream, bytes)| Chunk {
                stream,
                data: if is_text {
                    String::from_utf8_lossy(&bytes).into_owned()
                } else {
                    BASE64.encode(&bytes)
                },
            })
            .collect(),
        next_cursor: output.next.to_string(),
        dropped_bytes: output.dropped_bytes,
    }))
}

async fn stdin_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<StdinRequest>,
) -> Result<Json<StdinResponse>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common)?;
    let data = match req.encoding {
        Encoding::Text => req.data.into_bytes(),
        Encoding::Base64 => BASE64.decode(req.data.as_bytes()).map_err(|_| {
            RuntimeError::new(ErrorCode::InvalidArgument, "data is not valid base64")
        })?,
    };
    let exec = state.execs.get(&req.exec_id, identity.namespace_key())?;
    let wait = wait_time(req.wait_ms, DEFAULT_STDIN_WAIT_MS);
    exec.write_stdin(&data, req.eof, wait).await.map(Json)
}

async fn stop_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<StopRequest>,
) -> Result<Json<ExecStatus>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&req.common)?;
    let exec = state.execs.get(&req.exec_id, identity.namespace_key())?;
    Ok(Json(exec.stop_and_wait().await))
}

async fn list_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(common): JsonBody<CommonRequest>,
) -> Result<Json<ListResponse>, RuntimeError> {
    let identity = RuntimeIdentity::from_common(&common)?;
    let execs = state.execs.list(identity.namespace_key());
    Ok(Json(ListResponse { execs }))
}

fn wait_time(wait_ms: Option<u64>, default_ms: u64) -> Duration {
    Duration::from_millis(wait_ms.unwrap_or(default_ms).min(MAX_WAIT_MS))
}
