use super::*;

#[tokio::test]
async fn unavailable_bash_keeps_the_first_reason_and_the_file_endpoints() {
    let state = test_state();
    let health = state.bash_health.clone();
    health.latch_enforcement_failure("first");
    let reason = health.reason();
    health.latch_enforcement_failure("second");
    assert!(!health.is_ready());
    assert_eq!(health.reason(), reason);

    let (category, since) = health.failure().unwrap();
    assert_eq!(category, "enforcement");

    let app = app(state);
    let response = app
        .clone()
        .oneshot(get_request("/v1/status"))
        .await
        .unwrap();
    let status = error_body(response).await;
    assert_eq!(status["bash_failure"], "enforcement");
    let since = since.duration_since(std::time::UNIX_EPOCH).unwrap();
    assert_eq!(status["bash_failed_at"], since.as_secs());
    for (path, body) in [
        ("/v1/write", json!({"path": "note.txt", "content": "text"})),
        ("/v1/read", json!({"path": "note.txt"})),
    ] {
        let (status, _) = call(&app, path, body).await;
        assert_eq!(status, StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn disabled_bash_does_not_affect_readiness() {
    let mut state = test_state();
    state.command_supervisor = None;
    state.bash_health = BashHealth::disabled();
    let app = app(state);
    let get = |path: &'static str| app.clone().oneshot(get_request(path));

    assert_eq!(get("/readyz").await.unwrap().status(), StatusCode::OK);
    let status = error_body(get("/v1/status").await.unwrap()).await;
    assert_eq!(status["ok"], true, "{status}");
    assert_eq!(status["bash_enabled"], false);
    assert_eq!(status["bash_ready"], false);
    assert_eq!(status["readiness_error"], "");
    assert!(status.get("bash_failure").is_none(), "{status}");
    let metrics = get("/metrics").await.unwrap().into_body();
    let metrics = to_bytes(metrics, usize::MAX).await.unwrap();
    assert!(!String::from_utf8_lossy(&metrics).contains("agent_runtime_bash_ready"));

    let (status, body) = call(&app, "/v1/bash", json!({"command": "true"})).await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(body["code"], "bash_disabled");
}
