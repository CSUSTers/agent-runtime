//! What commands can do in the proot sandbox. Each test is skipped if proot is not installed.
use super::*;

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

async fn run(state: &AppState, command: &str) -> BashResponse {
    let request = BashRequest {
        common: common("namespace", "run"),
        command: command.into(),
        timeout: String::new(),
        timeout_ms: None,
        bash_env_version: None,
        env: Default::default(),
        skill_env: Vec::new(),
    };
    run_bash_for_test(state, &request).await.unwrap()
}

#[tokio::test]
async fn paths_of_the_operator_can_be_read_and_executed() {
    use std::os::unix::fs::PermissionsExt as _;

    let Some(mut state) = proot_state() else {
        return;
    };
    let host = tempdir().unwrap();
    std::fs::write(host.path().join("file"), "works\n").unwrap();
    let tool = host.path().join("tool");
    std::fs::write(&tool, "#!/bin/bash\necho runs\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    state.bash_sandbox.readonly_paths = [("", "/opt/tools"), ("file", "/single")]
        .map(|(name, sandbox)| exec::ReadonlyPath {
            host: host.path().join(name),
            sandbox: sandbox.into(),
        })
        .to_vec();
    let output = run(&state, "cat /opt/tools/file /single; /opt/tools/tool").await;
    assert_eq!(output.stdout, "works\nworks\nruns\n", "{output:?}");
}

#[tokio::test]
async fn only_harmless_parts_of_etc_are_visible() {
    let Some(state) = proot_state() else {
        return;
    };
    let output = run(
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
    let output = run(
        &state,
        "echo hello > file && ls -la file /workspace && stat -c %s /workspace/file",
    )
    .await;
    assert_eq!(output.exit_code, 0, "{output:?}");
    assert!(output.stdout.ends_with("\n6\n"), "{output:?}");
}

#[tokio::test]
async fn background_processes_do_not_change_the_end_of_a_command() {
    use std::io::Write as _;

    let Some(state) = proot_state() else {
        return;
    };
    if !state.bash_sandbox.proot_kill_on_exit {
        // Not a failure with AGENT_RUNTIME_TEST_REQUIRE_PROOT: Debian has only this version.
        let _ = writeln!(
            std::io::stderr(),
            "SKIP: this version of proot has no --kill-on-exit"
        );
        return;
    }
    let output = run(&state, "sleep 4 & exit 3").await;
    assert_eq!(output.exit_code, 3, "{output:?}");
    assert!(output.duration_ms < 3000, "{output:?}");
}

#[tokio::test]
async fn network_and_sessions_stay_forbidden() {
    let Some(state) = proot_state() else {
        return;
    };
    let output = run(
        &state,
        "setsid true; kill -0 0; : < /dev/tcp/127.0.0.1/9; true",
    )
    .await;
    for call in ["setsid failed", "kill: (0) -", "socket"] {
        let denied = format!("{call}: Operation not permitted").replace("-:", "-");
        assert!(output.stderr.contains(&denied), "{denied}: {output:?}");
    }
}
