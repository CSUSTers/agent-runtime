//! What commands can do in the proot sandbox. Each test is skipped if proot is not installed.
use super::{
    background_exec::{Client, texts},
    *,
};

fn proot_state() -> Option<AppState> {
    proot_available().then(|| {
        let mut state = test_state();
        state.bash_sandbox.effective = BashSandboxMode::Proot;
        let help = std::process::Command::new("proot").arg("--help").output();
        state.bash_sandbox.proot_kill_on_exit =
            String::from_utf8_lossy(&help.unwrap().stdout).contains("--kill-on-exit");
        state.max_output_chars = 4096;
        state
    })
}

#[tokio::test]
async fn paths_of_the_operator_can_be_read_and_executed() {
    let Some(mut state) = proot_state() else {
        return;
    };
    let host = tempdir().unwrap();
    std::fs::write(host.path().join("file"), "works\n").unwrap();
    sandbox_support::write_script(&host.path().join("tool"), "#!/bin/bash\necho runs\n");
    state.bash_sandbox.readonly_paths = [("", "/opt/tools"), ("file", "/single")]
        .map(|(name, sandbox)| exec::ReadonlyPath {
            host: host.path().join(name),
            sandbox: sandbox.into(),
        })
        .to_vec();
    let output = run_command(&state, "cat /opt/tools/file /single; /opt/tools/tool").await;
    assert_eq!(output.stdout, "works\nworks\nruns\n", "{output:?}");
}

#[tokio::test]
async fn only_harmless_parts_of_etc_are_visible() {
    let Some(state) = proot_state() else {
        return;
    };
    let output = run_command(
        &state,
        "id -un && getent hosts localhost && ! test -e /etc/shadow && ! test -e /etc/machine-id",
    )
    .await;
    assert_eq!(output.exit_code, 0, "{output:?}");
    let user = std::process::Command::new("id")
        .arg("-un")
        .output()
        .unwrap();
    let user = String::from_utf8(user.stdout).unwrap();
    assert!(output.stdout.starts_with(&user), "{output:?}");
}

#[tokio::test]
async fn files_can_be_examined() {
    let Some(state) = proot_state() else {
        return;
    };
    let output = run_command(
        &state,
        "echo hello > first && mv first file && ls -la file /workspace && stat -c %s /workspace/file",
    )
    .await;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert!(output.stdout.ends_with("\n6\n"), "{output:?}");
}

#[tokio::test]
async fn background_processes_do_not_change_the_end_of_a_command() {
    let Some(state) = proot_state() else {
        return;
    };
    if !state.bash_sandbox.proot_kill_on_exit {
        // Not a failure with AGENT_RUNTIME_TEST_REQUIRE_PROOT: Debian 13 has only such a version.
        return sandbox_support::skip("this version of proot has no --kill-on-exit");
    }
    let output = run_command(&state, "sleep 4 & exit 3").await;
    assert_eq!(output.exit_code, 3, "{output:?}");
    assert!(output.duration_ms < 3000, "{output:?}");
}

#[tokio::test]
async fn network_and_sessions_stay_forbidden() {
    let Some(state) = proot_state() else {
        return;
    };
    let output = run_command(
        &state,
        "setsid true; kill -0 0; : < /dev/tcp/127.0.0.1/9; true",
    )
    .await;
    for call in ["setsid failed", "kill: (0) -", "socket"] {
        let denied = format!("{call}: Operation not permitted").replace("-:", "-");
        assert!(output.stderr.contains(&denied), "{denied}: {output:?}");
    }
}

#[tokio::test]
async fn background_command_is_a_session_until_it_is_stopped() {
    let Some(state) = proot_state() else {
        return;
    };
    let client = Client::with_state(state);
    let id = client
        .create(json!({"command": "bash", "stdin": true}))
        .await;
    for (input, expected) in [
        ("mkdir sub; cd sub; X=1\npwd\n", "/workspace/sub\n"),
        ("sleep 1000 & echo $! > pid; echo $X\n", "1\n"),
    ] {
        let cursor = client.ok("/v1/exec/output", json!({ "exec_id": id })).await["next_cursor"]
            .as_str()
            .unwrap()
            .to_string();
        let write = json!({"exec_id": id, "data": input});
        client.ok("/v1/exec/stdin", write).await;
        let output = client.output(&id, &cursor).await;
        assert_eq!(texts(&output), expected, "{output}");
    }

    let status = client.ok("/v1/exec/stop", json!({"exec_id": id})).await;

    assert_eq!(status["termination"], "stopped");
    let pid = client.workspace().join("sub/pid");
    assert_background_process_exits(&pid).await;

    let command = json!({"command": "read line; echo \"got $line\"; exit 3", "stdin": true});
    let id = client.create(command).await;
    let write = json!({"exec_id": id, "data": "text", "eof": true});
    client.ok("/v1/exec/stdin", write).await;
    let (text, end) = client.finish(&id).await;
    assert_eq!(text, "got text\n");
    assert_eq!(end["exit_code"], 3, "{end}");
}
