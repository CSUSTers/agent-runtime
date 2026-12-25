use crate::fetch_protocol::SecretString;
use crate::{AppState, RuntimeError, error::ErrorCode, fetch_auth::constant_time_eq};
use axum::{
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use std::sync::Arc;

/// How callers prove that they may use the runtime. A caller that is let in can use every
/// namespace.
#[derive(Clone, Debug)]
pub enum RuntimeAuth {
    /// Requests need `Authorization: Bearer <token>`.
    Token(SecretString),
    /// Every request is let in.
    Disabled,
}

/// Runs before the body is read, so that callers without the token cannot make the runtime
/// buffer and parse it.
pub(super) async fn require_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Result<Response, RuntimeError> {
    if let RuntimeAuth::Token(expected) = &state.auth {
        check_token(&request, expected)?;
    }
    Ok(next.run(request).await)
}

/// The normal token is not enough for these endpoints, and the admin token is not enough for the
/// others.
pub(super) async fn require_admin_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Result<Response, RuntimeError> {
    match &state.admin_token {
        Some(expected) => check_token(&request, expected)?,
        None => return Err(unauthorized()),
    }
    Ok(next.run(request).await)
}

fn check_token(request: &Request, expected: &SecretString) -> Result<(), RuntimeError> {
    let supplied = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    if supplied.is_some_and(|token| {
        constant_time_eq(expected.expose_secret().as_bytes(), token.as_bytes())
    }) {
        Ok(())
    } else {
        Err(unauthorized())
    }
}

fn unauthorized() -> RuntimeError {
    RuntimeError::new(ErrorCode::Unauthorized, "unauthorized")
}
