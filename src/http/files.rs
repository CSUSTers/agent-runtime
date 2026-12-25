use super::{Route, json::JsonBody, run_leased};
use crate::{
    AppState, CommonRequest, DeleteRequest, DeleteResponse, EditRequest, GrepRequest, ListRequest,
    ListResponse, MoveRequest, MoveResponse, ReadBytesRequest, ReadRequest, RuntimeError,
    StatRequest, StatResponse, TextResponse, WriteBytesResponse, WriteRequest,
    error::ErrorCode,
    identity::Caller,
    workspace_fs::{
        WRITE_BYTES_DEFAULT_MAX_BYTES, WRITE_BYTES_HARD_MAX_BYTES, delete_path, edit_file,
        grep_files, list_files, move_path, open_workspace_file_stream, read_file, stat_file,
        write_file, write_workspace_bytes_stream,
    },
};
use axum::{
    Extension, Json,
    body::Body,
    extract::{RawQuery, State},
    http::{HeaderMap, HeaderName, header},
    response::Response,
    routing::post,
};
use std::{borrow::Cow, sync::Arc};
use url::form_urlencoded;

pub(super) fn routes() -> Vec<Route> {
    vec![
        ("/v1/read", post(read_handler)),
        ("/v1/read_bytes", post(read_bytes_handler)),
        ("/v1/write_bytes", post(write_bytes_handler)),
        ("/v1/grep", post(grep_handler)),
        ("/v1/list", post(list_handler)),
        ("/v1/stat", post(stat_handler)),
        ("/v1/delete", post(delete_handler)),
        ("/v1/move", post(move_handler)),
        ("/v1/write", post(write_handler)),
        ("/v1/edit", post(edit_handler)),
    ]
}

async fn read_bytes_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<ReadBytesRequest>,
) -> Result<Response, RuntimeError> {
    run_leased(
        &state,
        &req.common,
        caller,
        "read_bytes",
        |_| false,
        |identity, lease| open_workspace_file_stream(&state, &req, identity, lease),
    )
    .await
}

async fn write_bytes_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<WriteBytesResponse>, RuntimeError> {
    let query = query.as_deref().unwrap_or_default();
    let parameters = Parameters::new(&headers, query, &PARAMETERS)?;
    let common = CommonRequest {
        namespace: match caller {
            Caller::Main => Some(parameters.required("namespace")?),
            Caller::Namespace(_) => parameters.optional("namespace")?,
        },
        run_id: parameters.required("run_id")?,
        cwd: parameters
            .optional("cwd")?
            .unwrap_or_else(crate::default_cwd),
        unknown: Default::default(),
    };
    let path = parameters.required("path")?;
    let max_bytes = parse_max_bytes(parameters.optional("max_bytes")?)?;
    // Not optional: a blank value must not turn the comparison off.
    let expected_sha256 = parameters.get("expected_sha256")?;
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
    run_leased(
        &state,
        &common,
        caller,
        "write_bytes",
        |_| false,
        |identity, lease| {
            write_workspace_bytes_stream(
                &state,
                &common,
                &path,
                max_bytes,
                expected_sha256,
                identity,
                lease,
                body,
            )
        },
    )
    .await
    .map(Json)
}

/// The parameters of a request whose body has no place for them. `run_id` is either the header
/// `x-runtime-run-id` or the query parameter `run_id`. The query is for clients that cannot send
/// UTF-8 in headers.
pub(super) struct Parameters<'a> {
    headers: &'a HeaderMap,
    query: Vec<(Cow<'a, str>, Cow<'a, str>)>,
}

const PARAMETERS: [&str; 6] = [
    "namespace",
    "run_id",
    "path",
    "cwd",
    "max_bytes",
    "expected_sha256",
];

impl<'a> Parameters<'a> {
    /// Header fields with an unknown name are refused. Unknown query parameters are ignored, because
    /// proxies and other tools add some.
    pub(super) fn new(
        headers: &'a HeaderMap,
        query: &'a str,
        known: &[&str],
    ) -> Result<Self, RuntimeError> {
        let unknown = headers.keys().map(HeaderName::as_str).find(|header| {
            header.starts_with("x-runtime-")
                && !known.iter().any(|name| header_name(name) == *header)
        });
        if let Some(name) = unknown {
            return Err(RuntimeError::new(
                ErrorCode::InvalidArgument,
                format!("unknown header {name}"),
            ));
        }
        Ok(Self {
            headers,
            query: form_urlencoded::parse(query.as_bytes()).collect(),
        })
    }

    fn required(&self, name: &str) -> Result<String, RuntimeError> {
        self.optional(name)?.ok_or_else(|| {
            RuntimeError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "missing required header {} or query parameter {name}",
                    header_name(name)
                ),
            )
        })
    }

    /// A blank value counts as missing.
    pub(super) fn optional(&self, name: &str) -> Result<Option<String>, RuntimeError> {
        Ok(self.get(name)?.filter(|value| !value.trim().is_empty()))
    }

    pub(super) fn get(&self, name: &str) -> Result<Option<String>, RuntimeError> {
        let header = header_name(name);
        let invalid = |problem: String| RuntimeError::new(ErrorCode::InvalidArgument, problem);
        let mut query = self.query.iter().filter(|(key, _)| key == name);
        let value = match (self.headers.get(&header), query.next()) {
            (Some(_), Some(_)) => {
                return Err(invalid(format!(
                    "header {header} and query parameter {name} cannot be used together"
                )));
            }
            (Some(value), None) => std::str::from_utf8(value.as_bytes())
                .map_err(|_| invalid(format!("header {header} must be valid UTF-8")))?,
            (None, Some((_, value))) => {
                if query.next().is_some() {
                    return Err(invalid(format!("query parameter {name} is repeated")));
                }
                // The parser puts this character in place of invalid bytes.
                if value.contains(char::REPLACEMENT_CHARACTER) {
                    return Err(invalid(format!(
                        "query parameter {name} must be valid UTF-8"
                    )));
                }
                value
            }
            (None, None) => return Ok(None),
        };
        Ok(Some(value.to_string()))
    }
}

fn header_name(name: &str) -> String {
    format!("x-runtime-{}", name.replace('_', "-"))
}

fn parse_max_bytes(raw: Option<String>) -> Result<u64, RuntimeError> {
    let Some(raw) = raw else {
        return Ok(WRITE_BYTES_DEFAULT_MAX_BYTES);
    };
    match raw.trim().parse::<u64>() {
        Ok(max_bytes) if max_bytes > 0 => Ok(max_bytes.min(WRITE_BYTES_HARD_MAX_BYTES)),
        _ => Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "max_bytes must be a positive integer",
        )),
    }
}

pub(crate) async fn read_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<ReadRequest>,
) -> Result<Json<TextResponse>, RuntimeError> {
    run_leased(
        &state,
        &req.common,
        caller,
        "read",
        |response: &TextResponse| response.truncated,
        |identity, lease| read_file(&state, &req, identity, lease),
    )
    .await
    .map(Json)
}

pub(crate) async fn grep_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<GrepRequest>,
) -> Result<Json<TextResponse>, RuntimeError> {
    run_leased(
        &state,
        &req.common,
        caller,
        "grep",
        |response: &TextResponse| response.truncated,
        |identity, lease| grep_files(&state, &req, identity, lease),
    )
    .await
    .map(Json)
}

pub(crate) async fn write_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<WriteRequest>,
) -> Result<Json<TextResponse>, RuntimeError> {
    let common = req.common.clone();
    run_leased(
        &state,
        &common,
        caller,
        "write",
        |_| false,
        |identity, lease| write_file(&state, req, identity, lease),
    )
    .await
    .map(Json)
}

pub(crate) async fn edit_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<EditRequest>,
) -> Result<Json<TextResponse>, RuntimeError> {
    let common = req.common.clone();
    run_leased(
        &state,
        &common,
        caller,
        "edit",
        |_| false,
        |identity, lease| edit_file(&state, req, identity, lease),
    )
    .await
    .map(Json)
}

pub(crate) async fn list_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<ListRequest>,
) -> Result<Json<ListResponse>, RuntimeError> {
    run_leased(
        &state,
        &req.common,
        caller,
        "list",
        |response: &ListResponse| response.truncated,
        |identity, lease| list_files(&state, &req, identity, lease),
    )
    .await
    .map(Json)
}

async fn stat_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<StatRequest>,
) -> Result<Json<StatResponse>, RuntimeError> {
    run_leased(
        &state,
        &req.common,
        caller,
        "stat",
        |_| false,
        |identity, lease| stat_file(&state, &req, identity, lease),
    )
    .await
    .map(Json)
}

async fn delete_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<DeleteRequest>,
) -> Result<Json<DeleteResponse>, RuntimeError> {
    run_leased(
        &state,
        &req.common,
        caller,
        "delete",
        |_| false,
        |identity, lease| delete_path(&state, &req, identity, lease),
    )
    .await
    .map(Json)
}

async fn move_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<MoveRequest>,
) -> Result<Json<MoveResponse>, RuntimeError> {
    run_leased(
        &state,
        &req.common,
        caller,
        "move",
        |_| false,
        |identity, lease| move_path(&state, &req, identity, lease),
    )
    .await
    .map(Json)
}
