use super::{Route, json::JsonBody};
use crate::{
    AppState, RuntimeError,
    identity::Caller,
    tools::{self, ListedTool, ToolRequest},
};
use axum::{
    Extension, Json,
    extract::{RawQuery, State},
    response::IntoResponse,
    routing::{get, post},
};
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use url::form_urlencoded;

pub(super) fn routes() -> Vec<Route> {
    vec![
        ("/v1/tools", get(list_handler)),
        ("/v1/tools/call", post(call_handler)),
    ]
}

#[derive(Serialize)]
struct ListResponse {
    tools: Vec<ListedTool>,
}

#[derive(Serialize)]
struct CallResponse {
    text: String,
    is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
    #[serde(skip_serializing_if = "Value::is_null")]
    result: Value,
}

async fn list_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    RawQuery(query): RawQuery,
) -> Result<Json<ListResponse>, RuntimeError> {
    let query = query.unwrap_or_default();
    let policy = form_urlencoded::parse(query.as_bytes())
        .find_map(|(name, value)| (name == "fetch_policy").then_some(value));
    let tools = tools::list(&state, &caller, policy.as_deref())?;
    Ok(Json(ListResponse { tools }))
}

async fn call_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    JsonBody(req): JsonBody<ToolRequest>,
) -> Result<impl IntoResponse, RuntimeError> {
    let answer = tools::call(state, caller, req).await?;
    let response = CallResponse {
        text: answer.text,
        is_error: answer.code.is_some(),
        code: answer.code.map(|code| code.as_str()),
        result: answer.result,
    };
    // The request metrics count the code as if it was an error of the endpoint.
    Ok((answer.code.map(Extension), Json(response)))
}
