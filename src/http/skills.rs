use super::Route;
use crate::AppState;
use axum::{extract::State, http::header, response::IntoResponse, routing::get};
use std::sync::Arc;

pub(super) fn routes() -> Vec<Route> {
    vec![("/v1/skills", get(skills_handler))]
}

async fn skills_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/json")],
        state.skill_snapshot.json_bytes(),
    )
}
