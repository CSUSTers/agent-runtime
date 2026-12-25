use crate::{AppState, RuntimeError, error::ErrorCode};
use axum::{
    BoxError, Json,
    body::{Body, Bytes},
    extract::{FromRequest, Request, rejection::JsonRejection},
    http::StatusCode,
};
use futures_util::{StreamExt as _, stream};
use serde::de::DeserializeOwned;
use std::{error::Error, iter, sync::Arc, time::Duration};
use tokio::time::{error::Elapsed, timeout};
use tracing::info;

/// Fields that hold environment variables. Every problem in them except for an unknown field is
/// `runtime_env_request`.
const ENVIRONMENT_FIELDS: [&str; 3] = ["bash_env_version", "env", "skill_env"];

/// No request has that many. Each of them can need a hundred times more memory than its text.
const MAX_VALUES: usize = 10_000;

type DataError = serde_path_to_error::Error<serde_json::Error>;

/// A JSON request body. Unlike `axum::Json`, a rejected body is reported like any other error,
/// and the message never repeats a value of the body: it can be a secret.
pub(crate) struct JsonBody<T>(pub(crate) T);

impl<T: DeserializeOwned> FromRequest<Arc<AppState>> for JsonBody<T> {
    type Rejection = RuntimeError;

    async fn from_request(request: Request, state: &Arc<AppState>) -> Result<Self, RuntimeError> {
        let path = request.uri().path().to_string();
        let result = read(request, state).await;
        result.map(Self).inspect_err(|error| {
            info!(%path, code = error.code.as_str(), error = %error.message, "request body rejected");
        })
    }
}

async fn read<T: DeserializeOwned>(
    request: Request,
    state: &Arc<AppState>,
) -> Result<T, RuntimeError> {
    let refused = |rejection: JsonRejection| rejection_error(&rejection, state);
    let (parts, body) = request.into_parts();
    let body = with_idle_timeout(body, state.transfer_idle_timeout);
    let body = Bytes::from_request(Request::from_parts(parts.clone(), body), state).await;
    let body = body.map_err(|rejection| refused(rejection.into()))?;
    check_values(&body)?;
    let request = Request::from_parts(parts, body.into());
    let Json(value) = Json::from_request(request, state).await.map_err(refused)?;
    Ok(value)
}

/// Refuses a JSON text with very many values before they are read.
pub(crate) fn check_values(text: &[u8]) -> Result<(), RuntimeError> {
    let (mut values, mut in_string, mut is_escaped) = (0, false, false);
    for byte in text {
        match byte {
            _ if is_escaped => is_escaped = false,
            b'\\' => is_escaped = true,
            b'"' => in_string = !in_string,
            b'[' | b'{' | b',' if !in_string => values += 1,
            _ => {}
        }
    }
    if values > MAX_VALUES {
        let message = format!("more than {MAX_VALUES} values in one request");
        return Err(RuntimeError::new(ErrorCode::InvalidBody, message));
    }
    Ok(())
}

/// The body fails with `Elapsed` when no data arrives for `idle_timeout`.
fn with_idle_timeout(body: Body, idle_timeout: Duration) -> Body {
    let chunks = body.into_data_stream();
    Body::from_stream(stream::unfold(chunks, move |mut chunks| async move {
        let chunk = match timeout(idle_timeout, chunks.next()).await {
            Ok(chunk) => chunk?.map_err(BoxError::from),
            Err(elapsed) => Err(elapsed.into()),
        };
        Some((chunk, chunks))
    }))
}

fn rejection_error(rejection: &JsonRejection, state: &AppState) -> RuntimeError {
    match rejection {
        JsonRejection::MissingJsonContentType(_) => RuntimeError::new(
            ErrorCode::UnsupportedMediaType,
            "Content-Type must be application/json",
        ),
        JsonRejection::JsonSyntaxError(_) => {
            RuntimeError::new(ErrorCode::InvalidJson, "request body is not valid JSON")
        }
        JsonRejection::JsonDataError(error) => data_error(cause(error)),
        _ if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => RuntimeError::new(
            ErrorCode::BodyTooLarge,
            format!(
                "request body exceeds {} bytes; use /v1/write_bytes for large files",
                state.max_json_body_bytes
            ),
        ),
        _ if cause::<Elapsed>(rejection).is_some() => RuntimeError::new(
            ErrorCode::BodyTimeout,
            format!(
                "request body could not be read: no data was received for {} seconds",
                state.transfer_idle_timeout.as_secs()
            ),
        ),
        _ => RuntimeError::new(ErrorCode::BodyIncomplete, "request body could not be read"),
    }
}

/// The first error of type `E` in `error` and its sources.
fn cause<'a, E: Error + 'static>(error: &'a (dyn Error + 'static)) -> Option<&'a E> {
    iter::successors(Some(error), |error| (**error).source()).find_map(|error| error.downcast_ref())
}

fn data_error(error: Option<&DataError>) -> RuntimeError {
    let invalid = |message: String| RuntimeError::new(ErrorCode::InvalidBody, message);
    let Some(error) = error else {
        return invalid("request body has an invalid field".to_string());
    };
    let path = error.path().to_string();
    // A dot is followed by a name that the caller has chosen. It could be a secret, too.
    let path = path.split('.').next().unwrap_or_default();
    let field = path.split('[').next().unwrap_or_default();
    let text = error.inner().to_string();
    let text = text
        .rsplit_once(" at line ")
        .map_or(&*text, |(text, _)| text);
    if let Some(text) = text.strip_prefix("unknown field `") {
        let name = text
            .rsplit_once("`, expected ")
            .map_or(text, |(name, _)| name);
        return RuntimeError::unknown_field(name);
    }
    if ENVIRONMENT_FIELDS.contains(&field) {
        return RuntimeError::new(ErrorCode::RuntimeEnvRequest, "runtime_env_request");
    }
    if text.starts_with("missing field `") || text.starts_with("duplicate field `") {
        return invalid(text.to_string());
    }
    if field.is_empty() {
        // The path of these three fields is lost because they are flattened into the request.
        return invalid(
            "request body must be an object in which `namespace`, `run_id` and `cwd` are strings"
                .to_string(),
        );
    }
    match text.rsplit_once(", expected ") {
        Some((_, expected)) => invalid(format!("field `{path}` is invalid: expected {expected}")),
        None => invalid(format!("field `{path}` is invalid")),
    }
}
