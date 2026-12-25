use crate::{AppState, RuntimeError, error::ErrorCode};
use axum::{
    Json,
    extract::{FromRequest, Request, rejection::JsonRejection},
    http::StatusCode,
};
use serde::de::DeserializeOwned;
use std::{error::Error, iter, sync::Arc};
use tracing::info;

/// Fields that hold environment variables. Every problem in them is `runtime_env_request`.
const ENVIRONMENT_FIELDS: [&str; 3] = ["bash_env_version", "env", "skill_env"];

type DataError = serde_path_to_error::Error<serde_json::Error>;

/// A JSON request body. Unlike `axum::Json`, a rejected body is reported like any other error,
/// and the message never repeats a value of the body: it can be a secret.
pub(super) struct JsonBody<T>(pub(super) T);

impl<T: DeserializeOwned> FromRequest<Arc<AppState>> for JsonBody<T> {
    type Rejection = RuntimeError;

    async fn from_request(request: Request, state: &Arc<AppState>) -> Result<Self, RuntimeError> {
        let path = request.uri().path().to_string();
        let error = match Json::from_request(request, state).await {
            Ok(Json(value)) => return Ok(Self(value)),
            Err(rejection) => rejection_error(&rejection, state.max_json_body_bytes),
        };
        info!(%path, code = error.code.as_str(), error = %error.message, "request body rejected");
        Err(error)
    }
}

fn rejection_error(rejection: &JsonRejection, max_bytes: usize) -> RuntimeError {
    match rejection {
        JsonRejection::MissingJsonContentType(_) => RuntimeError::new(
            ErrorCode::UnsupportedMediaType,
            "Content-Type must be application/json",
        ),
        JsonRejection::JsonSyntaxError(_) => {
            RuntimeError::new(ErrorCode::InvalidJson, "request body is not valid JSON")
        }
        JsonRejection::JsonDataError(error) => data_error(
            iter::successors(Some(error as &(dyn Error + 'static)), |error| {
                (**error).source()
            })
            .find_map(|error| error.downcast_ref::<DataError>()),
        ),
        _ if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => RuntimeError::new(
            ErrorCode::BodyTooLarge,
            format!("request body exceeds {max_bytes} bytes; use /v1/write_bytes for large files"),
        ),
        _ => RuntimeError::new(ErrorCode::BodyIncomplete, "request body could not be read"),
    }
}

fn data_error(error: Option<&DataError>) -> RuntimeError {
    let invalid = |message: String| RuntimeError::new(ErrorCode::InvalidBody, message);
    let Some(error) = error else {
        return invalid("request body has an invalid field".to_string());
    };
    let path = error.path().to_string();
    let field = path.split(['.', '[']).next().unwrap_or_default();
    if ENVIRONMENT_FIELDS.contains(&field) {
        return RuntimeError::new(ErrorCode::RuntimeEnvRequest, "runtime_env_request");
    }
    let text = error.inner().to_string();
    let text = text
        .rsplit_once(" at line ")
        .map_or(&*text, |(text, _)| text);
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
