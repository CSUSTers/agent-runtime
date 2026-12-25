use super::*;

const TOKEN: &str = "Bearer secret";

fn protected_app() -> Router {
    let mut state = test_state();
    state.auth = RuntimeAuth::Token(SecretString::new("secret"));
    app(state)
}

async fn send(app: &Router, mut request: Request<Body>, token: &'static str) -> StatusCode {
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, token.parse().unwrap());
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    to_bytes(response.into_body(), usize::MAX).await.unwrap();
    status
}

async fn scrape(app: &Router) -> String {
    let mut request = get_request("/metrics");
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, TOKEN.parse().unwrap());
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

fn assert_samples(text: &str, samples: &[&str]) {
    for sample in samples {
        assert!(
            text.lines().any(|line| line == *sample),
            "missing {sample} in\n{text}"
        );
    }
}

#[tokio::test]
async fn metrics_count_requests_that_never_reach_a_handler() {
    let app = protected_app();
    let read = |namespace: serde_json::Value| {
        request_with_json(
            "/v1/read",
            json!({"namespace": namespace, "run_id": "my-run", "path": "missing"}),
        )
    };
    let statuses = [
        send(&app, read(json!("my-namespace")), "Bearer wrong").await,
        send(&app, read(json!(1)), TOKEN).await,
        send(&app, read(json!("my-namespace")), TOKEN).await,
        send(&app, get_request("/no/such/route"), TOKEN).await,
        send(&app, get_request("/metrics"), "Bearer wrong").await,
        send(&app, get_request("/v1/status"), TOKEN).await,
    ];
    assert_eq!(
        statuses.map(|status| status.as_u16()),
        [401, 422, 400, 404, 401, 200]
    );

    let text = scrape(&app).await;
    assert_samples(
        &text,
        &[
            r#"agent_runtime_requests_total{op="read",code="unauthorized"} 1"#,
            r#"agent_runtime_requests_total{op="read",code="invalid_body"} 1"#,
            r#"agent_runtime_requests_total{op="read",code="path_not_found"} 1"#,
            r#"agent_runtime_requests_total{op="unknown",code="route_not_found"} 1"#,
            r#"agent_runtime_requests_total{op="metrics",code="unauthorized"} 1"#,
            r#"agent_runtime_requests_total{op="status",code="ok"} 1"#,
            r#"agent_runtime_request_duration_seconds_bucket{op="read",le="+Inf"} 3"#,
            r#"agent_runtime_request_duration_seconds_count{op="read"} 3"#,
        ],
    );
    for private in ["my-namespace", "my-run", "/no/such"] {
        assert!(!text.contains(private), "{private} in\n{text}");
    }
}

#[tokio::test]
async fn metrics_report_commands_and_workspace_use() {
    let app = protected_app();
    assert_samples(
        &scrape(&app).await,
        &[
            "agent_runtime_bash_ready 1",
            "agent_runtime_commands_active 0",
            "agent_runtime_workspace_limit_bytes 67108864",
        ],
    );
    for (command, timeout) in [("exit 3", "5s"), ("exit 0", "5s"), ("sleep 5", "20ms")] {
        let request = request_with_json(
            "/v1/bash",
            json!({
                "namespace": "ns",
                "run_id": "run",
                "command": command,
                "timeout": timeout,
            }),
        );
        send(&app, request, TOKEN).await;
    }
    for content in ["first", "longer text"] {
        let request = request_with_json(
            "/v1/write",
            json!({"namespace": "ns", "run_id": "run", "path": "a.txt", "content": content}),
        );
        assert_eq!(send(&app, request, TOKEN).await, StatusCode::OK);
    }
    assert_samples(
        &scrape(&app).await,
        &[
            r#"agent_runtime_commands_total{result="exited"} 2"#,
            r#"agent_runtime_commands_total{result="timeout"} 1"#,
            "agent_runtime_workspace_bytes 11",
        ],
    );
}
