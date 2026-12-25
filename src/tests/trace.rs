use super::*;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn full_trace_disk_does_not_affect_requests_but_is_reported() {
    let mut state = test_state();
    state.trace_sink = JsonlTraceSink::new("/dev/full".into(), 1000, 5);
    let app = app(state);
    for _ in 0..2 {
        let response = app
            .clone()
            .oneshot(request_with_json(
                "/v1/write",
                json!({"namespace": "ns", "run_id": "run", "path": "a.txt", "content": "text"}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let status = app
        .clone()
        .oneshot(get_request("/v1/status"))
        .await
        .unwrap();
    let status = error_body(status).await;
    assert_eq!(status["ok"], true);
    assert_eq!(status["trace_write_failures"], 2);
    let metrics = app.oneshot(get_request("/metrics")).await.unwrap();
    let metrics = to_bytes(metrics.into_body(), usize::MAX).await.unwrap();
    assert!(
        String::from_utf8_lossy(&metrics)
            .contains("\nagent_runtime_trace_write_failures_total 2\n")
    );
}

#[tokio::test]
async fn failed_operations_have_their_code_in_the_trace() {
    let state = test_state();
    let path = state.trace_sink.path().to_path_buf();
    let response = app(state)
        .oneshot(request_with_json(
            "/v1/read",
            json!({"namespace": "ns", "run_id": "run", "path": "missing"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(record["ok"], false);
    assert_eq!(record["code"], "path_not_found");
}
