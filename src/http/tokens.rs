//! Tokens for one namespace. Nothing is stored: the signature proves that somebody with the main
//! token has issued them.
use super::{Route, json::JsonBody, write_workspace_trace};
use crate::{
    AppState, RuntimeAuth, RuntimeError,
    bash::check_policy_name,
    error::ErrorCode,
    fetch_auth::{MIN_SIGNING_KEY_BYTES, SigningKey, unix_seconds},
    fetch_protocol::SecretString,
    identity::{
        MAX_NAMESPACE_BYTES, NamespaceClaims, namespace_storage_key, validate_identity_value,
    },
};
use axum::{Json, extract::State, routing::post};
use serde::{Deserialize, Serialize};
use std::{
    sync::Arc,
    time::{Instant, SystemTime},
};

const MAX_LIFETIME_SECS: i64 = 365 * 24 * 3600;

pub(super) fn routes() -> Vec<Route> {
    vec![("/v1/tokens", post(create_handler))]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateRequest {
    namespace: String,
    expires_in_secs: i64,
    #[serde(default)]
    fetch_policy: Option<String>,
}

#[derive(Serialize)]
struct CreateResponse {
    token: SecretString,
    expires_at: i64,
}

async fn create_handler(
    State(state): State<Arc<AppState>>,
    JsonBody(req): JsonBody<CreateRequest>,
) -> Result<Json<CreateResponse>, RuntimeError> {
    let start = Instant::now();
    let key = signing_key(&state.auth).ok_or_else(|| {
        RuntimeError::new(
            ErrorCode::Forbidden,
            format!(
                "tokens for one namespace need an AGENT_RUNTIME_TOKEN of at least {MIN_SIGNING_KEY_BYTES} bytes"
            ),
        )
    })?;
    validate_identity_value("namespace", &req.namespace, MAX_NAMESPACE_BYTES)?;
    if !(1..=MAX_LIFETIME_SECS).contains(&req.expires_in_secs) {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            format!("expires_in_secs must be between 1 and {MAX_LIFETIME_SECS}"),
        ));
    }
    check_policy_name(req.fetch_policy.as_deref())?;
    let now = unix_seconds(SystemTime::now())
        .map_err(|error| RuntimeError::internal("the clock is wrong", error))?;
    let claims = NamespaceClaims {
        namespace: req.namespace,
        fetch_policy: req.fetch_policy,
        expires_at: now + req.expires_in_secs,
    };
    let token = key.issue_token(&claims);
    let namespace_key = namespace_storage_key(&claims.namespace);
    write_workspace_trace(&state, "create_token", &namespace_key, start, None, false).await;
    Ok(Json(CreateResponse {
        token,
        expires_at: claims.expires_at,
    }))
}

/// What a token says that is valid now.
pub(super) fn verify(auth: &RuntimeAuth, token: &str) -> Option<NamespaceClaims> {
    let claims: NamespaceClaims = signing_key(auth)?.verify_token(token).ok()?;
    let now = unix_seconds(SystemTime::now()).ok()?;
    (claims.expires_at > now).then_some(claims)
}

/// `None` without a main token, or with one that is so short that whoever has a signed token could
/// find it out by trying.
fn signing_key(auth: &RuntimeAuth) -> Option<SigningKey> {
    let RuntimeAuth::Token(main_token) = auth else {
        return None;
    };
    let main_key = SigningKey::new(main_token.expose_secret()).ok()?;
    Some(main_key.derive(b"agent-runtime namespace token"))
}
