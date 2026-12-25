use super::*;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn full_trace_disk_does_not_affect_requests_but_is_reported() {
    let mut state = test_state();
    state.trace_sink = JsonlTraceSink::new("/dev/full".into(), 1000, 5);
    let app = app(state);
    for _ in 0..2 {
        let write = json!({"path": "a.txt", "content": "text"});
        assert_eq!(call(&app, "/v1/write", write).await.0, StatusCode::OK);
    }
    let (_, status) = get(&app, "/v1/status").await;
    assert_eq!(status["ok"], true);
    assert_eq!(status["trace_write_failures"], 2);
    let metrics = app.oneshot(get_request("/metrics")).await.unwrap();
    let metrics = to_bytes(metrics.into_body(), usize::MAX).await.unwrap();
    assert!(
        String::from_utf8_lossy(&metrics)
            .contains("\nagent_runtime_trace_write_failures_total 2\n")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn command_is_recorded_if_its_client_leaves_while_it_runs() {
    let limit = Duration::from_secs(10);
    let mut state = test_state();
    let supervisor = CommandSupervisor::test_direct().with_max_concurrent(1, limit);
    state.bash_health = supervisor.health();
    state.command_supervisor = Some(supervisor);
    let request = |command: &str| {
        let body = json!({"command": command});
        app(state.clone()).oneshot(request_in_ns("/v1/bash", body))
    };
    let running = tokio::spawn(request("touch started; sleep 1000"));
    let started = test_workspace(&state, "ns").join("started");
    let both_clients_leave = async {
        wait_until("the command starts", || started.exists()).await;
        // The command of this one is in the queue and never starts.
        let queued = timeout(Duration::from_millis(50), request("exit 0"));
        assert!(queued.await.is_err());
        running.abort();
        state.background_tasks.close();
        state.background_tasks.wait().await;
    };
    timeout(limit, both_clients_leave).await.unwrap();

    let trace = std::fs::read_to_string(state.trace_sink.path()).unwrap();
    assert_eq!(trace.lines().count(), 1, "{trace}");
    let record: serde_json::Value = serde_json::from_str(&trace).unwrap();
    assert_eq!(record["op"], "bash");
    assert_eq!(record["termination"], "canceled");
}

#[tokio::test]
async fn failed_operations_have_their_code_in_the_trace() {
    let state = test_state();
    let path = state.trace_sink.path().to_path_buf();
    let (status, _) = call(&app(state), "/v1/read", json!({"path": "missing"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let record: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(record["ok"], false);
    assert_eq!(record["code"], "path_not_found");
}
