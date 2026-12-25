//! What the real programs say about variables that are missing or that have no effect.
#![cfg(target_os = "linux")]

use std::{net::TcpListener, process::Command};

/// Everything that the program has written until its end.
fn output(program: &str, variables: &[(&str, &str)]) -> String {
    let directory = tempfile::tempdir().unwrap();
    let output = Command::new(program)
        .current_dir(directory.path())
        .env_clear()
        .envs(variables.iter().copied())
        .output()
        .unwrap();
    assert!(!output.status.success());
    String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
}

#[test]
fn the_runtime_names_all_missing_variables_at_once() {
    let program = env!("CARGO_BIN_EXE_agent-runtime");
    let output = output(program, &[("AGENT_RUNTIME_FETCH_ENABLED", "true")]);
    for name in [
        "AGENT_RUNTIME_TOKEN",
        "AGENT_RUNTIME_WORKSPACE_MAX_BYTES",
        "AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT",
        "AGENT_RUNTIME_CGROUP_ROOT",
        "AGENT_FETCH_SOCKET",
        "AGENT_FETCH_HMAC_KEY_FILE",
        "AGENT_FETCH_POLICY_VERSION",
    ] {
        assert!(output.contains(name), "{name}: {output}");
    }
}

#[test]
fn variables_without_an_effect_are_named() {
    // The runtime ends because the address is in use.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let output_of_runtime = output(
        env!("CARGO_BIN_EXE_agent-runtime"),
        &[
            ("AGENT_RUNTIME_ADDR", &addr),
            ("AGENT_RUNTIME_TOKEN", "token"),
            ("AGENT_RUNTIME_WORKSPACE_MAX_BYTES", "1000000"),
            ("AGENT_RUNTIME_BASH_ENABLED", "false"),
            ("AGENT_RUNTIME_COMAND_TIMEOUT_SECS", "secret-value"),
            ("AGENT_FETCH_SOCKET", "/run/fetch.sock"),
            ("AGENT_RUNTIME_ALLOW_ROOT", "true"),
        ],
    );
    let names = r#""names":"AGENT_FETCH_SOCKET, AGENT_RUNTIME_COMAND_TIMEOUT_SECS""#;
    assert!(output_of_runtime.contains(names), "{output_of_runtime}");
    assert!(!output_of_runtime.contains("secret-value"));

    // The broker ends because there is no key.
    let output_of_broker = output(
        env!("CARGO_BIN_EXE_agent-fetch-broker"),
        &[
            ("AGENT_FETCH_SOCKET", "/missing/fetch.sock"),
            ("AGENT_FETCH_PEER_UID", "10001"),
            ("AGENT_FETCH_PEER_GID", "10001"),
            ("AGENT_FETCH_HMAC_KEY_FILE", "/missing/fetch.key"),
            ("AGENT_FETCH_DNS_SERVERS", "192.0.2.53:53"),
            ("AGENT_FETCH_AUDIT_PATH", "/missing/audit.jsonl"),
            ("AGENT_FETCH_POLICY_VERSION", "1"),
            ("AGENT_FETCH_MAX_REQUEST", "10"),
        ],
    );
    let warning = "environment variables have no effect: AGENT_FETCH_MAX_REQUEST\n";
    assert!(output_of_broker.contains(warning), "{output_of_broker}");
}
