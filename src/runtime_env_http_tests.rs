#[tokio::test]
async fn env_wire_rejections_are_safe_and_precede_launch() {
    let mut state = test_state();
    state.command_supervisor = None;
    let workspace = test_workspace(&state, "ns");
    let router = app(state);
    for (mut request, message) in [
        (json!({"bash_env_version":2,"env":{"API_KEY":"synthetic-secret"}}), "runtime_env_version"),
        (json!({"bash_env_version":2}), "runtime_env_version"),
        (json!({"bash_env_version":1,"env":{"PATH":"synthetic-secret"}}), "runtime_env_reserved: PATH"),
        (json!({"bash_env_version":1,"env":{"synthetic-secret":"x"}}), "runtime_env_name"),
        (json!({"bash_env_version":1,"env":{"API_KEY":false}}), "runtime_env_request"),
        (json!({"bash_env_version":1,"skill_env":[{"source":"runtime-global","name":"missing","skill_sha256":"wrong"}]}), "runtime_env_skill"),
        (json!({"bash_env_version":1,"skill_env":[{"source":"bot-local","name":"/absolute/path","env":{}}]}), "runtime_env_skill"),
    ] {
        request["command"] = json!("echo must-not-run");
        let (status, body) = call(&router, "/v1/bash", request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, json!({"error":message,"code":message.split(':').next(),"retryable":false}));
        assert!(!body.to_string().contains("synthetic-secret"));
    }
    for (field, message) in [("env", "unknown field `env`"), ("synthetic-secret", "request body has an unknown field")] {
        let mut layer = json!({"source":"runtime-global","name":"missing","skill_sha256":"wrong"});
        layer[field] = json!("synthetic-secret");
        let request = json!({"command":"echo must-not-run","skill_env":[layer]});
        let (status, body) = call(&router, "/v1/bash", request).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body, json!({"error":message,"code":"invalid_body","retryable":false}));
    }
    let response = router.clone().oneshot(Request::builder().method("POST").uri("/v1/bash")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"namespace":"ns","run_id":"run","command":"echo no","bash_env_version":1,"env":{"API_KEY":"one","API_KEY":"synthetic-secret"}}"#)).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_body(response).await, json!({"error":"runtime_env_request","code":"runtime_env_request","retryable":false}));
    for layer in [
        r#"{"source":"bot-local","source":"runtime-global","name":"s","env":{}}"#,
        r#"{"source":"bot-local","name":"s","name":"other","env":{}}"#,
    ] {
        let body = format!(
            r#"{{"namespace":"ns","run_id":"run","command":"echo no","bash_env_version":1,"skill_env":[{layer}]}}"#
        );
        let response = router.clone().oneshot(Request::builder().method("POST").uri("/v1/bash")
            .header("content-type", "application/json")
            .body(Body::from(body)).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error_body(response).await, json!({"error":"runtime_env_request","code":"runtime_env_request","retryable":false}));
    }
    assert!(!workspace.exists());
}

#[tokio::test]
async fn env_http_capability_real_child_precedence_and_request_isolation() {
    let mut state = test_state();
    state.max_output_chars = 16 * 1024;
    let skills = tempfile::tempdir().unwrap();
    std::fs::create_dir(skills.path().join("global")).unwrap();
    std::fs::write(skills.path().join("global/SKILL.md"), "# Global\nExample skill.").unwrap();
    std::fs::write(skills.path().join("global/.env"), "GLOBAL_MARKER=global-synthetic\nPRIORITY=global\n").unwrap();
    state.skill_snapshot = skills::FrozenSkillSnapshot::load(Some(skills.path())).unwrap();
    let hash = state.skill_snapshot.snapshot().skills[0].sha256.clone();
    let router = app(state);
    let (_, status) = get(&router, "/v1/status").await;
    assert_eq!(status["runtime_env"], true);
    assert_eq!(status["bash_env_version"], 1);
    let public = router.clone().oneshot(get_request("/v1/skills")).await.unwrap();
    let public = to_bytes(public.into_body(), usize::MAX).await.unwrap();
    assert!(!String::from_utf8_lossy(&public).contains("global-synthetic"));
    assert!(!String::from_utf8_lossy(&public).contains("GLOBAL_MARKER"));
    let command = if cfg!(windows) { "set" } else { "env" };
    let (status, body) = call(&router, "/v1/bash", json!({
        "command":command,
        "env":{"PRIORITY":"base", "NODE_ENV":"production", "HTTPS_PROXY":"http://proxy.invalid", "LITERAL_MARKER":"${HOME} $(echo not-executed) `id` \\n #literal"},
        "skill_env":[
            {"source":"inline", "name":"local", "env":{"PRIORITY":"local", "LOCAL_MARKER":"local-synthetic"}},
            {"source":"runtime-global", "name":"global", "skill_sha256":hash}
        ]
    })).await;
    assert_eq!(status, StatusCode::OK);
    let body: BashResponse = serde_json::from_value(body).unwrap();
    assert_eq!(body.exit_code, 0, "{}", body.stderr);
    assert_eq!(body.bash_env_version, 1);
    let values: std::collections::BTreeMap<_,_> = body.stdout.lines().filter_map(|l| l.split_once('=')).collect();
    assert_eq!(values["PRIORITY"], "base");
    assert_eq!(values["GLOBAL_MARKER"], "global-synthetic");
    assert_eq!(values["LOCAL_MARKER"], "local-synthetic");
    assert_eq!(values["NODE_ENV"], "production");
    assert_eq!(values["HTTPS_PROXY"], "http://proxy.invalid");
    assert_eq!(values["LITERAL_MARKER"], "${HOME} $(echo not-executed) `id` \\n #literal");
    assert_eq!(values["AGENT_FETCH_CONTROL_FD"], "4");
    for mut request in [json!({}), json!({"env":{},"skill_env":[]}), json!({"env":null,"skill_env":null})] {
        request["command"] = json!(command);
        let (status, body) = call(&router, "/v1/bash", request).await;
        assert_eq!(status, StatusCode::OK);
        let body: BashResponse = serde_json::from_value(body).unwrap();
        for absent in ["PRIORITY=", "GLOBAL_MARKER=", "LOCAL_MARKER=", "LITERAL_MARKER="] {
            assert!(!body.stdout.contains(absent), "environment persisted across requests");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn env_http_full_spec_budget_rejects_without_target_or_jail_leak() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let router = app(state);
    let (status, body) = call(&router, "/v1/bash", json!({
        "command":format!("echo no > must-not-exist; {}", "\u{1}".repeat(100_000)),
        "bash_env_version":1,"env":{"API_KEY":"synthetic-small"}
    })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "command_too_large");
    assert!(body["error"].as_str().unwrap().contains("524288 bytes together"));
    assert!(!workspace.join("must-not-exist").exists());
}
