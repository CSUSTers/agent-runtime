use super::*;

fn request(fetch_policy: Option<&str>) -> BashRequest {
    let mut request = serde_json::json!({
        "namespace": "fetch-policy",
        "run_id": "run",
        "command": "echo ran > marker",
    });
    if let Some(policy) = fetch_policy {
        request["fetch_policy"] = policy.into();
    }
    serde_json::from_value(request).unwrap()
}

#[tokio::test]
async fn the_response_names_the_policy_that_applied() {
    let mut state = test_state();
    for (policy, applied) in [
        (None, "public"),
        (Some("github"), "github"),
        (Some("none"), "none"),
    ] {
        let response = run_bash_for_test(&state, &request(policy)).await.unwrap();
        assert_eq!(response.fetch_policy, applied);
    }
    state.fetch_proxy = state.fetch_proxy.with_policy("none");
    let response = run_bash_for_test(&state, &request(None)).await.unwrap();
    assert_eq!(response.fetch_policy, "none");

    let (_, status) = get(&app(state), "/v1/status").await;
    assert_eq!(status["fetch_policy_supported"], true);
    assert_eq!(status["fetch_default_policy"], "none");
}

#[tokio::test]
async fn an_impossible_policy_name_is_an_error_and_not_ignored() {
    let state = test_state();
    let long = "a".repeat(65);
    for policy in ["", "a b", "../public", long.as_str()] {
        let error = run_bash_for_test(&state, &request(Some(policy))).await;
        assert_eq!(
            error.unwrap_err().code,
            ErrorCode::InvalidArgument,
            "{policy}"
        );
    }
    let workspace = state.workspace_root.join(hash("fetch-policy"));
    assert!(!workspace.join("marker").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn background_commands_have_a_policy_too() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    for (policy, applied) in [
        (json!(null), "public"),
        (json!("github"), "github"),
        (json!("none"), "none"),
    ] {
        let body = json!({"command": "true", "fetch_policy": policy});
        let (status, exec) = call(&app, "/v1/exec", body).await;
        assert_eq!(status, StatusCode::OK, "{exec}");
        assert_eq!(exec["fetch_policy"], applied);
        let stop = json!({"exec_id": exec["exec_id"]});
        let (_, ended) = call(&app, "/v1/exec/stop", stop).await;
        assert_eq!(ended["fetch_policy"], applied);
    }

    let body = json!({"command": "touch marker", "fetch_policy": "../public"});
    let (status, error) = call(&app, "/v1/exec", body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(error["code"], "invalid_argument");
    assert!(!workspace.join("marker").exists());
}
