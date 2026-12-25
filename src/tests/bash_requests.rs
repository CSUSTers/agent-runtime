use super::*;

#[tokio::test]
async fn impossible_commands_and_directories_are_request_errors() {
    let state = test_state();
    let app = app(state.clone());
    let long = "d/".repeat(2100);
    for (command, cwd, code) in [
        ("echo a\0b", ".", "invalid_argument"),
        ("true", "a\0b", "invalid_argument"),
        ("true", long.as_str(), "name_too_long"),
    ] {
        let body = json!({"namespace": "ns", "run_id": "run", "command": command, "cwd": cwd});
        let response = app
            .clone()
            .oneshot(request_with_json("/v1/bash", body))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{code}");
        assert_eq!(error_body(response).await["code"], code);
    }
    assert!(state.bash_health.is_ready());
    // Nothing was created for them.
    assert!(!test_workspace(&state, "ns").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn commands_beyond_the_limit_wait_and_are_then_rejected() {
    let run = |state: &AppState, command: &str| {
        let body = json!({"namespace": "ns", "run_id": "run", "command": command});
        let app = app(state.clone());
        tokio::spawn(async move {
            let request = request_with_json("/v1/bash", body);
            let response = app.oneshot(request).await.unwrap();
            (response.status(), error_body(response).await)
        })
    };
    for (queue_timeout, status) in [
        (Duration::from_millis(50), StatusCode::TOO_MANY_REQUESTS),
        (Duration::from_secs(10), StatusCode::OK),
    ] {
        let mut state = test_state();
        let supervisor = CommandSupervisor::test_direct().with_max_concurrent(1, queue_timeout);
        state.bash_health = supervisor.health();
        state.command_supervisor = Some(supervisor);

        let first = run(&state, "touch started; sleep 0.5; echo first");
        let started = test_workspace(&state, "ns").join("started");
        wait_until("the command starts", || started.exists()).await;
        let second = run(&state, "echo second");

        let (second_status, body) = second.await.unwrap();
        assert_eq!(second_status, status, "{body}");
        if status == StatusCode::TOO_MANY_REQUESTS {
            assert_eq!(body["code"], "too_many_commands");
        }
        let (first_status, body) = first.await.unwrap();
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(body["stdout"], "first\n");
        assert!(state.bash_health.is_ready());
    }
}
