use super::*;

async fn bash(state: &AppState, command: &str) -> (StatusCode, serde_json::Value) {
    let body = json!({"command": command});
    call(&app(state.clone()), "/v1/bash", body).await
}

#[tokio::test]
async fn long_commands_are_accepted_up_to_the_limit_of_the_kernel() {
    let state = test_state();
    // The quotes and line breaks need more space in the config of the launcher.
    let line = "\"quoted\" text\n";
    let text = line.repeat(40_000 / line.len());
    let write = format!("cat > file <<'EOF'\n{text}EOF\n");
    let (status, body) = bash(&state, &write).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let file = test_workspace(&state, "ns").join("file");
    assert_eq!(std::fs::read_to_string(file).unwrap(), text);

    let longest = format!("echo works #{}", "x".repeat(131_071 - 12));
    assert_eq!(longest.len(), 131_071);
    let (status, body) = bash(&state, &longest).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["stdout"], "works\n");

    let (status, body) = bash(&state, &format!("{longest}x")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "command_too_large");
    assert!(body["error"].as_str().unwrap().contains("131071"), "{body}");
    assert!(state.bash_health.is_ready());
}
