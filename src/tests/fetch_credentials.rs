use super::{background_exec::Client, *};
use std::collections::BTreeMap;

const SECRET: &str = "Bearer very-secret";
/// Of all names and values together.
const MAX_BYTES: usize = 8 * 1024;

#[tokio::test]
async fn impossible_credentials_are_refused_before_the_command_starts() {
    let state = test_state();
    let marker = test_workspace(&state, "ns").join("marker");
    let app = app(state);
    let many = (0..17).map(|number| (number.to_string(), SECRET));
    for (credentials, reason) in [
        (json!(many.collect::<BTreeMap<_, _>>()), "at most 16 values"),
        (
            json!({"name": "x".repeat(MAX_BYTES + 1 - "name".len())}),
            "at most 8192 bytes",
        ),
        (json!({"": SECRET}), "names in fetch_credentials"),
        (
            json!({"very-secret name": SECRET}),
            "names in fetch_credentials",
        ),
        (json!({"code-host": ""}), "the value of code-host"),
        (
            json!({"code-host": "very-secret\nx-other: value"}),
            "the value of code-host",
        ),
    ] {
        for path in ["/v1/bash", "/v1/exec"] {
            let body = json!({"command": "touch marker", "fetch_credentials": credentials});
            let (status, error) = call(&app, path, body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
            assert_eq!(error["code"], "invalid_argument");
            let text = error["error"].as_str().unwrap();
            assert!(text.contains(reason), "{reason}: {text}");
            assert!(!text.contains("very-secret"), "{text}");
        }
    }
    assert!(!marker.exists());
}

#[tokio::test]
async fn credentials_are_not_in_the_environment_and_the_trace() {
    let mut state = test_state();
    state.max_output_chars = 16 * 1024;
    // As many and as much as possible.
    let mut credentials = (0..16)
        .map(|number| (number.to_string(), SECRET.to_string()))
        .collect::<BTreeMap<_, _>>();
    let bytes = credentials
        .iter()
        .map(|(name, value)| name.len() + value.len());
    let rest = MAX_BYTES - bytes.sum::<usize>();
    credentials
        .get_mut("0")
        .unwrap()
        .push_str(&"x".repeat(rest));
    let body = json!({"command": "env", "fetch_credentials": credentials});

    let without_fetch = RuntimeFetchProxy::disabled(state.workspace_budget.clone());
    for fetch_proxy in [state.fetch_proxy.clone(), without_fetch] {
        state.fetch_proxy = fetch_proxy;
        let client = Client::with_state(state.clone());
        let output = client.ok("/v1/bash", body.clone()).await;
        let id = client.create(body.clone()).await;
        for seen in [output.to_string(), client.finish(&id).await.0] {
            assert!(seen.contains("PATH="), "{seen}");
            assert!(!seen.contains("very-secret"), "{seen}");
        }
    }
    let trace = std::fs::read_to_string(state.trace_sink.path()).unwrap();
    assert!(trace.contains("exec_end"), "{trace}");
    assert!(!trace.contains("very-secret"), "{trace}");
}
