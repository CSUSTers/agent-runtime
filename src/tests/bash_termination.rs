//! What the caller of a command learns about its end.
use super::*;

async fn bash(state: &AppState, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    call(&app(state.clone()), "/v1/bash", body).await
}

#[tokio::test]
async fn output_before_the_timeout_is_returned() {
    let state = test_state();
    let command = "echo progress; echo problem >&2; sleep 10";
    let (status, body) = bash(&state, json!({"command": command, "timeout": "0.3s"})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["termination"], "timeout");
    assert_eq!(body["exit_code"], -1);
    assert_eq!(body["timeout_ms"], 300);
    assert_eq!(body["stdout"], "progress\n");
    assert_eq!(body["stderr"], "problem\n");
    assert_eq!(body["bash_env_version"], 1);
    assert!(body.get("error").is_none());

    // Otherwise it would be hard to find in the trace, because the request succeeded.
    let trace = std::fs::read(state.trace_sink.path()).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&trace).unwrap();
    assert_eq!(record["ok"], true);
    assert_eq!(record["termination"], "timeout");
}

#[tokio::test]
async fn exit_codes_and_signals_are_told_apart() {
    let state = test_state();
    for (command, termination, exit_code, signal) in [
        ("exit 255", "exited", 255, None),
        ("kill -SEGV $$", "signal", -1, Some(11)),
        ("bash -c 'kill -9 $$'; exit $?", "exited", 137, None),
    ] {
        let (status, body) = bash(&state, json!({"command": command})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["termination"], termination, "{command}");
        assert_eq!(body["exit_code"], exit_code, "{command}");
        assert_eq!(body["signal"].as_i64(), signal, "{command}");
    }
}

#[tokio::test]
async fn commands_that_the_runtime_cancels_return_their_output() {
    for shut_down in [true, false] {
        let state = test_state();
        let started = test_workspace(&state, "ns").join("started");
        let end = async {
            wait_until("the command starts", || started.exists()).await;
            if shut_down {
                state.command_supervisor.as_ref().unwrap().shutdown().await;
            } else {
                state.bash_health.latch_enforcement_failure("test");
            }
        };
        let command = "echo progress; touch started; sleep 10";

        let ((status, body), ()) = tokio::join!(bash(&state, json!({"command": command})), end);

        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["termination"], "canceled");
        assert_eq!(body["exit_code"], -1);
        assert_eq!(body["stdout"], "progress\n");
    }
}

#[tokio::test]
async fn dropped_bytes_are_counted_for_each_stream() {
    let state = test_state();
    let command =
        "echo short; echo first >&2; head -c 1000 /dev/zero | tr '\\0' x >&2; echo last >&2";
    let (_, body) = bash(&state, json!({"command": command})).await;

    assert_eq!(body["stdout"], "short\n");
    assert_eq!(body["stdout_dropped_bytes"], 0);
    assert_eq!(body["truncated"], true);
    let stderr = body["stderr"].as_str().unwrap();
    assert!(stderr.starts_with("first\n") && stderr.ends_with("last\n"));
    assert!(stderr.len() <= state.max_output_chars);
    let dropped = body["stderr_dropped_bytes"].as_u64().unwrap();
    assert!(stderr.contains(&format!("\n[truncated: {dropped} bytes dropped]\n")));
}

#[tokio::test]
async fn timeout_is_reported_as_it_was_applied() {
    let state = test_state();
    for (request, timeout_ms) in [
        (json!({}), 5000),
        (json!({"timeout": ""}), 5000),
        (json!({"timeout": "1m0s"}), 5000),
        (json!({"timeout": "3"}), 3000),
        (json!({"timeout": "1.5s"}), 1500),
        (json!({"timeout_ms": 1234}), 1234),
    ] {
        let mut body = request.clone();
        body["command"] = json!("true");
        let (status, body) = bash(&state, body).await;
        assert_eq!(status, StatusCode::OK, "{request}: {body}");
        assert_eq!(body["timeout_ms"], timeout_ms, "{request}");
    }
}

#[tokio::test]
async fn invalid_timeouts_are_rejected_before_the_command_runs() {
    let state = test_state();
    for request in [
        json!({"timeout": "90 seconds"}),
        json!({"timeout": "-5s"}),
        json!({"timeout": "1sec"}),
        json!({"timeout": "0"}),
        json!({"timeout": "0ms"}),
        json!({"timeout_ms": 0}),
        json!({"timeout": "5s", "timeout_ms": 5000}),
    ] {
        let mut body = request.clone();
        body["command"] = json!("touch executed");
        let (status, body) = bash(&state, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{request}");
        assert_eq!(body["code"], "invalid_argument", "{request}");
        let error = body["error"].as_str().unwrap();
        assert!(error.contains("1.5s") || error.contains("timeout_ms"));
    }
    assert!(!test_workspace(&state, "ns").join("executed").exists());
}
