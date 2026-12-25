use super::Route;
use crate::AppState;
use axum::{Json, extract::State, routing::get};
use std::sync::Arc;

pub(super) fn routes() -> Vec<Route> {
    vec![("/v1/capabilities", get(capabilities_handler))]
}

async fn capabilities_handler(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let mut capabilities = state.capabilities.clone();
    if let (Some(supervisor), Some(programs)) = (state.supervisor(), state.programs.get()) {
        capabilities["commands"]["max_concurrent"] = supervisor.max_concurrent().into();
        capabilities["programs"] = programs.as_slice().into();
    }
    Json(capabilities)
}
