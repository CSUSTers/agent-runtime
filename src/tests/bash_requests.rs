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
        let body = json!({"command": command, "cwd": cwd});
        let (status, body) = call(&app, "/v1/bash", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{code}");
        assert_eq!(body["code"], code);
    }
    assert!(state.bash_health.is_ready());
    // Nothing was created for them.
    assert!(!test_workspace(&state, "ns").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn directory_of_a_sandbox_that_cannot_be_prepared_is_removed() {
    let mut state = test_state();
    state.bash_sandbox.effective = BashSandboxMode::Proot;
    // The mount point for this file is a directory already.
    state.bash_sandbox.readonly_paths = vec![exec::ReadonlyPath {
        host: "/etc/passwd".into(),
        sandbox: "/tmp".into(),
    }];

    let (_, body) = call(&app(state.clone()), "/v1/bash", json!({"command": "true"})).await;

    assert_eq!(body["code"], "internal", "{body}");
    let jail = command_jail_path_under_test(&state.workspace_root, &common("ns", "run"), "id");
    let left = std::fs::read_dir(jail.parent().unwrap()).unwrap();
    assert_eq!(left.count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn relative_working_directory_is_the_same_for_files_and_commands() {
    let client = background_exec::Client::with_state(test_state());
    let file = json!({"cwd": "sub", "path": "a.txt", "content": "text"});
    client.ok("/v1/write", file).await;
    let command = json!({"cwd": "sub", "command": "cat a.txt"});
    let output = client.ok("/v1/bash", command.clone()).await;
    assert_eq!(output["stdout"], "text", "{output}");
    let id = client.create(command).await;
    assert_eq!(client.finish(&id).await.0, "text");
    assert!(!client.workspace().join("sub/sub").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn commands_beyond_the_limit_wait_and_are_then_rejected() {
    let run = |state: &AppState, command: &str| {
        let body = json!({"command": command});
        let app = app(state.clone());
        tokio::spawn(async move { call(&app, "/v1/bash", body).await })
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
