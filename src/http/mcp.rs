//! The tools for models over the Model Context Protocol, for programs that already speak it. There
//! is no session and no stream: every request gets one JSON object. The specification is at
//! <https://modelcontextprotocol.io/specification/2026-07-28>.
use super::{Route, files::Parameters, json::JsonBody};
use crate::{
    AppState, CommonRequest, RuntimeError,
    error::ErrorCode,
    identity::{Caller, RuntimeIdentity},
    tools,
};
use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderMap, HeaderName, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::post,
};
use data_encoding::BASE64;
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// The newest first. The specification calls it modern: each request says all that the server has
/// to know. The others are legacy: they start with the method `initialize`.
const VERSIONS: [&str; 4] = ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];
/// Many clients give up after 60 seconds.
const MAX_COMMAND_TIME: Duration = Duration::from_secs(50);
/// How long a client may keep the list of tools.
const TTL_MS: u64 = 300_000;

const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const HEADER_MISMATCH: i32 = -32020;
const UNSUPPORTED_VERSION: i32 = -32022;

pub(super) fn routes() -> Vec<Route> {
    vec![("/mcp", post(handler))]
}

#[derive(Deserialize)]
struct Message {
    #[serde(rename = "jsonrpc", deserialize_with = "check_version")]
    _jsonrpc: (),
    /// A notification has none. It gets no answer.
    #[serde(default, deserialize_with = "present_id")]
    id: Option<Id>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Id {
    Integer(i64),
    String(String),
}

fn check_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    match &*String::deserialize(deserializer)? {
        "2.0" => Ok(()),
        _ => Err(D::Error::custom("not version 2.0")),
    }
}

/// `null` is not the same as no id: it is invalid.
fn present_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Id>, D::Error> {
    Id::deserialize(deserializer).map(Some)
}

/// Why a request has no result.
enum Failure {
    /// An error of the protocol.
    Protocol(StatusCode, Value),
    /// The same as on the other endpoints.
    Http(RuntimeError),
}

fn protocol_error(status: StatusCode, code: i32, message: &str) -> Failure {
    Failure::Protocol(status, json!({"code": code, "message": message}))
}

impl From<RuntimeError> for Failure {
    fn from(error: RuntimeError) -> Self {
        let bad_request = StatusCode::BAD_REQUEST;
        match error.code {
            ErrorCode::InvalidJson => protocol_error(bad_request, PARSE_ERROR, &error.message),
            ErrorCode::InvalidBody => {
                let message = "request body must be a single JSON-RPC 2.0 request or notification";
                protocol_error(bad_request, INVALID_REQUEST, message)
            }
            // It is about a header. Some clients hide the text if the status is not 200.
            ErrorCode::InvalidArgument => {
                protocol_error(StatusCode::OK, INVALID_REQUEST, &error.message)
            }
            _ => Self::Http(error),
        }
    }
}

async fn handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    body: Result<JsonBody<Message>, RuntimeError>,
) -> Result<Response, RuntimeError> {
    check_origin(&headers)?;
    let mut response = json!({"jsonrpc": "2.0"});
    let result = match body {
        Ok(JsonBody(message)) => {
            let Some(id) = &message.id else {
                return Ok(StatusCode::ACCEPTED.into_response());
            };
            response["id"] = json!(id);
            answer(state, caller, &headers, &message).await
        }
        Err(error) => Err(error.into()),
    };
    // The request metrics count the code as if it was an error of the endpoint.
    let (status, code) = match result {
        Ok((code, result)) => {
            response["result"] = result;
            (StatusCode::OK, code)
        }
        Err(Failure::Protocol(status, error)) => {
            response["error"] = error;
            (status, Some(ErrorCode::InvalidArgument))
        }
        Err(Failure::Http(error)) => return Err(error),
    };
    Ok((status, code.map(Extension), Json(response)).into_response())
}

/// A browser tells in this header which page has sent the request.
fn check_origin(headers: &HeaderMap) -> Result<(), RuntimeError> {
    let host = |name: HeaderName| {
        let uri = Uri::try_from(headers.get(name)?.as_bytes()).ok()?;
        Some(uri.host()?.to_ascii_lowercase())
    };
    if headers.contains_key(header::ORIGIN) && host(header::ORIGIN) != host(header::HOST) {
        return Err(RuntimeError::new(
            ErrorCode::Forbidden,
            "the headers Origin and Host are for different hosts",
        ));
    }
    Ok(())
}

/// Returns the result, and an error code if a tool has failed.
async fn answer(
    state: Arc<AppState>,
    caller: Caller,
    headers: &HeaderMap,
    message: &Message,
) -> Result<(Option<ErrorCode>, Value), Failure> {
    let is_modern = is_modern(headers, message)?;
    let (identity, fetch_policy) = identity_and_policy(headers, &caller)?;
    // `bash` uses the limit in its description and for the command.
    let state = AppState {
        command_timeout: state.command_timeout.min(MAX_COMMAND_TIME),
        ..AppState::clone(&state)
    };
    let server = json!({"name": env!("CARGO_PKG_NAME"), "version": env!("CARGO_PKG_VERSION")});
    let capabilities = json!({"tools": {}});
    let mut code = None;
    let mut result = match &*message.method {
        "initialize" if !is_modern => {
            let requested = &message.params["protocolVersion"];
            let version = VERSIONS[1..].iter().find(|version| requested == **version);
            json!({
                "protocolVersion": version.unwrap_or(&VERSIONS[1]),
                "capabilities": capabilities,
                "serverInfo": server,
            })
        }
        "ping" if !is_modern => json!({}),
        "server/discover" if is_modern => json!({
            "supportedVersions": VERSIONS,
            "capabilities": capabilities,
        }),
        "tools/list" => {
            let tools = tools::list(&state, &caller, fetch_policy.as_deref())?;
            let tools = tools.into_iter().map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": tool.input_schema,
                })
            });
            json!({"tools": tools.collect::<Vec<_>>()})
        }
        "tools/call" => {
            let invalid = |message| protocol_error(StatusCode::OK, INVALID_PARAMS, message);
            let name = message.params["name"].as_str().unwrap_or_default();
            if !tools::exists(&state, name) {
                return Err(invalid("unknown tool"));
            }
            let request = json!({
                "namespace": identity.namespace(),
                "run_id": identity.run_id(),
                "fetch_policy": fetch_policy,
                "name": name,
                "arguments": message.params["arguments"],
            });
            let request = serde_json::from_value(request)
                .map_err(|_| invalid("`arguments` must be an object"))?;
            let text = match tools::call(Arc::new(state), caller, request).await {
                Ok(answer) => {
                    code = answer.code;
                    answer.text
                }
                // The model gets these, too. There is no host program that could solve them.
                Err(error) => {
                    code = Some(error.code);
                    error.message
                }
            };
            json!({"content": [{"type": "text", "text": text}], "isError": code.is_some()})
        }
        _ => {
            let status = if is_modern {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::OK
            };
            return Err(protocol_error(status, METHOD_NOT_FOUND, "unknown method"));
        }
    };
    if is_modern {
        result["resultType"] = "complete".into();
        result["_meta"] = json!({"io.modelcontextprotocol/serverInfo": server});
        if message.method != "tools/call" {
            result["ttlMs"] = TTL_MS.into();
            // The tools depend on the token and on the headers.
            result["cacheScope"] = "private".into();
        }
    }
    Ok((code, result))
}

/// What the host program has decided is in headers, because the protocol has no place for it.
fn identity_and_policy(
    headers: &HeaderMap,
    caller: &Caller,
) -> Result<(RuntimeIdentity, Option<String>), RuntimeError> {
    let parameters = Parameters::new(headers, "", &["namespace", "run_id", "fetch_policy"])?;
    let common = CommonRequest {
        namespace: parameters.optional("namespace")?,
        run_id: parameters
            .optional("run_id")?
            .unwrap_or_else(|| "mcp".to_string()),
        cwd: crate::default_cwd(),
        unknown: Default::default(),
    };
    if common.namespace.is_none() && *caller == Caller::Main {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "missing required header x-runtime-namespace",
        ));
    }
    let identity = RuntimeIdentity::from_common(&common, caller.clone())?;
    // Not optional: a blank value must not select the default policy.
    Ok((identity, parameters.get("fetch_policy")?))
}

/// Finds out the version of a request. A modern one repeats parts of its body in headers, for
/// proxies that do not read the body, and the server has to compare them.
fn is_modern(headers: &HeaderMap, message: &Message) -> Result<bool, Failure> {
    if message.method == "initialize" {
        return Ok(false);
    }
    let header = |name| {
        let value = headers.get(name)?;
        Some(String::from_utf8_lossy(value.as_bytes()))
    };
    let mismatch = |name: &str| {
        let message = format!("the header {name} must have the same value as the body");
        protocol_error(StatusCode::BAD_REQUEST, HEADER_MISMATCH, &message)
    };

    let meta = &message.params["_meta"];
    let version = meta["io.modelcontextprotocol/protocolVersion"].as_str();
    let requested = header("mcp-protocol-version");
    if version.is_some() && requested.as_deref() != version {
        return Err(mismatch("MCP-Protocol-Version"));
    }
    let Some(requested) = requested else {
        return Ok(false);
    };
    if !VERSIONS.contains(&&*requested) {
        let error = json!({
            "code": UNSUPPORTED_VERSION,
            "message": "unsupported protocol version",
            "data": {"supported": VERSIONS, "requested": requested},
        });
        return Err(Failure::Protocol(StatusCode::BAD_REQUEST, error));
    }
    if requested != VERSIONS[0] {
        return Ok(false);
    }

    if header("mcp-method").as_deref() != Some(&message.method) {
        return Err(mismatch("Mcp-Method"));
    }
    if message.method == "tools/call" {
        let name = message.params["name"].as_str().unwrap_or_default();
        let encoded = format!("=?base64?{}?=", BASE64.encode(name.as_bytes()));
        if header("mcp-name").is_none_or(|value| value != name && value != encoded) {
            return Err(mismatch("Mcp-Name"));
        }
    }
    if version.is_none() || !meta["io.modelcontextprotocol/clientCapabilities"].is_object() {
        let message = "`_meta` must have io.modelcontextprotocol/protocolVersion and \
                       io.modelcontextprotocol/clientCapabilities";
        let status = StatusCode::BAD_REQUEST;
        return Err(protocol_error(status, INVALID_PARAMS, message));
    }
    Ok(true)
}
