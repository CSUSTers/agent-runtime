use super::tokens;
use crate::fetch_protocol::SecretString;
use crate::{
    AppState, RuntimeError, error::ErrorCode, fetch_auth::constant_time_eq, identity::Caller,
};
use axum::{
    extract::{Request, State},
    http::header,
    middleware::Next,
    response::Response,
};
use std::sync::Arc;

/// How callers prove that they may use the runtime.
#[derive(Clone, Debug)]
pub enum RuntimeAuth {
    /// Requests need `Authorization: Bearer <token>`. Whoever has this token can use every
    /// namespace and issue tokens for a single one.
    Token(SecretString),
    /// Every request is let in and can use every namespace.
    Disabled,
}

/// Runs before the body is read, so that callers without a token cannot make the runtime buffer
/// and parse it. The handlers get the [`Caller`].
pub(super) async fn require_token(
    State(state): State<Arc<AppState>>,
    mut request: Request,
    next: Next,
) -> Result<Response, RuntimeError> {
    let caller = authenticate(&state.auth, &request)?;
    request.extensions_mut().insert(caller);
    Ok(next.run(request).await)
}

/// A token for one namespace is not enough for these endpoints.
pub(super) async fn require_main_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Result<Response, RuntimeError> {
    match authenticate(&state.auth, &request)? {
        Caller::Main => Ok(next.run(request).await),
        Caller::Namespace(_) => Err(RuntimeError::new(
            ErrorCode::Forbidden,
            "a token for one namespace cannot use this endpoint",
        )),
    }
}

/// The other tokens are not enough for these endpoints, and the admin token is not enough for the
/// others.
pub(super) async fn require_admin_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Result<Response, RuntimeError> {
    let supplied = bearer_token(&request)?;
    match &state.admin_token {
        Some(expected) if is_token(expected, supplied) => Ok(next.run(request).await),
        _ => Err(unauthorized()),
    }
}

fn authenticate(auth: &RuntimeAuth, request: &Request) -> Result<Caller, RuntimeError> {
    let RuntimeAuth::Token(main_token) = auth else {
        return Ok(Caller::Main);
    };
    let supplied = bearer_token(request)?;
    if is_token(main_token, supplied) {
        return Ok(Caller::Main);
    }
    tokens::verify(auth, supplied)
        .map(Caller::Namespace)
        .ok_or_else(unauthorized)
}

fn bearer_token(request: &Request) -> Result<&str, RuntimeError> {
    request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(unauthorized)
}

fn is_token(expected: &SecretString, supplied: &str) -> bool {
    constant_time_eq(expected.expose_secret().as_bytes(), supplied.as_bytes())
}

fn unauthorized() -> RuntimeError {
    RuntimeError::new(ErrorCode::Unauthorized, "unauthorized")
}
