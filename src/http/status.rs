use super::Route;
use crate::{AppState, StatusResponse, runtime_env};
use axum::{Json, extract::State, http::StatusCode, routing::get};
use std::{sync::Arc, time::UNIX_EPOCH};

const FILE_API_VERSION: u32 = 1;

pub(super) fn routes() -> Vec<Route> {
    vec![("/v1/status", get(status_handler))]
}

pub(super) fn public_routes() -> Vec<Route> {
    vec![
        ("/healthz", get(healthz_handler)),
        ("/readyz", get(readyz_handler)),
    ]
}

/// The process runs and answers. Stays 200 when bash is unavailable, so that nobody restarts a
/// runtime whose file endpoints still work.
async fn healthz_handler() -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true }))
}

/// Same condition as `ok` in `/v1/status`.
async fn readyz_handler(
    State(state): State<Arc<AppState>>,
) -> (StatusCode, Json<serde_json::Value>) {
    let fetch_ready = !fetch_required(&state) || state.fetch_proxy.recently_ready().await;
    let ready = fetch_ready && readiness_errors(&state, None).is_empty();
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(serde_json::json!({ "ready": ready })))
}

fn fetch_required(state: &AppState) -> bool {
    state.require_fetch_for_readiness && state.fetch_proxy.is_enabled()
}

pub(super) fn bash_ready(state: &AppState) -> bool {
    state.supervisor().is_some() && state.bash_health.is_ready()
}

fn supervisor_dumpable() -> bool {
    crate::sandbox::runtime_supervisor_dumpable().unwrap_or(true)
}

fn readiness_errors(state: &AppState, fetch_error: Option<&String>) -> Vec<String> {
    let mut errors = Vec::new();
    if !bash_ready(state) && !state.bash_health.is_disabled() {
        errors.push(state.bash_health.reason());
    }
    if let Some(reason) = fetch_error
        && fetch_required(state)
    {
        errors.push(format!("fetch broker unavailable: {reason}"));
    }
    if supervisor_dumpable() {
        errors.push("runtime supervisor is dumpable".to_string());
    }
    errors
}

async fn status_handler(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    let fetch = state.fetch_proxy.probe().await;
    let readiness_errors = readiness_errors(&state, fetch.as_ref().err());
    let sandbox = state.sandbox();
    let bash_enabled = !state.bash_health.is_disabled();
    let bash_failure = state.bash_health.failure().filter(|_| bash_enabled);
    Json(StatusResponse {
        file_api_version: FILE_API_VERSION,
        runtime_env: true,
        bash_env_version: runtime_env::BASH_ENV_VERSION,
        ok: readiness_errors.is_empty(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        workspace_root: state.workspace_root.display().to_string(),
        skills_root: state
            .skills_root
            .as_ref()
            .map(|root| root.display().to_string())
            .unwrap_or_default(),
        skills_skipped: state.skill_snapshot.skipped().to_vec(),
        bash_sandbox: sandbox.effective.as_str().to_string(),
        bash_sandbox_configured: sandbox.configured.as_str().to_string(),
        bash_sandbox_landlock_policy: sandbox.landlock_policy.as_str().to_string(),
        bash_sandbox_fallback_reason: sandbox.fallback_reason.clone(),
        bash_sandbox_landlock_abi: sandbox.landlock_abi,
        bash_sandbox_landlock_error: sandbox.landlock_error.clone(),
        bash_sandbox_loopback_error: sandbox.loopback_error.clone(),
        bash_sandbox_ptrace_blocked: sandbox.ptrace_blocked,
        bash_enabled,
        bash_ready: bash_ready(&state),
        bash_failure: bash_failure.map(|(category, _)| category),
        bash_failed_at: bash_failure
            .and_then(|(_, since)| since.duration_since(UNIX_EPOCH).ok())
            .map(|since| since.as_secs()),
        fetch_enabled: state.fetch_proxy.is_enabled(),
        fetch_ready: fetch.is_ok(),
        fetch_warning: fetch.unwrap_or_default(),
        fetch_policy_supported: true,
        fetch_default_policy: state.fetch_proxy.policy().to_string(),
        supervisor_dumpable: supervisor_dumpable(),
        policy_version: state.fetch_proxy.policy_version().to_string(),
        trace_write_failures: state.trace_sink.write_failures(),
        readiness_error: readiness_errors.join("; "),
    })
}
