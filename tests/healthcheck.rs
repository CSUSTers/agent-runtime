// Windows programs need some variables of the environment.
#![cfg(unix)]

use agent_runtime::{
    AppState, ResolvedSandbox, RuntimeAuth, app, exec::BashHealth, namespace_gate::NamespaceGate,
    runtime_fetch_proxy::RuntimeFetchProxy, skills::FrozenSkillSnapshot, trace::JsonlTraceSink,
    workspace_budget::WorkspaceBudget,
};
use std::{net::SocketAddr, time::Duration};

/// A runtime that is embedded as a library and cannot run commands.
async fn start_runtime(root: &std::path::Path) -> SocketAddr {
    let workspace_budget = WorkspaceBudget::new(root.join("workspaces"), 1024).unwrap();
    let state = AppState {
        workspace_root: workspace_budget.root().to_path_buf(),
        skills_root: None,
        skill_snapshot: FrozenSkillSnapshot::empty(),
        auth: RuntimeAuth::Token(agent_runtime::fetch_protocol::SecretString::new("secret")),
        max_output_chars: 1024,
        max_json_body_bytes: 1024,
        command_timeout: Duration::from_secs(1),
        trace_sink: JsonlTraceSink::disabled(),
        bash_sandbox: ResolvedSandbox::default(),
        command_supervisor: None,
        late_bash: Default::default(),
        bash_health: BashHealth::unavailable("bash unavailable", "test"),
        capabilities: Default::default(),
        programs: Default::default(),
        fetch_proxy: RuntimeFetchProxy::disabled(workspace_budget.clone()),
        require_fetch_for_readiness: false,
        workspace_budget,
        namespace_gate: NamespaceGate::default(),
        read_bytes_max_bytes: 1024,
        transfer_idle_timeout: Duration::from_secs(60),
        shutdown: Default::default(),
        trash: Default::default(),
        admin_token: None,
        last_use: Default::default(),
        background_tasks: Default::default(),
        execs: Default::default(),
        metrics: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app(state)).await });
    addr
}

async fn healthcheck(addr: &str, argument: &str) -> bool {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_agent-runtime"))
        .arg(argument)
        .env_clear()
        .env("AGENT_RUNTIME_ADDR", addr)
        .output()
        .await
        .unwrap()
        .status
        .success()
}

#[tokio::test]
async fn healthcheck_command_needs_only_the_address() {
    let root = tempfile::tempdir().unwrap();
    let port = start_runtime(root.path()).await.port();
    assert!(healthcheck(&format!("127.0.0.1:{port}"), "healthcheck").await);
    assert!(healthcheck(&format!("0.0.0.0:{port}"), "healthcheck").await);
    assert!(!healthcheck(&format!("127.0.0.1:{port}"), "helthcheck").await);

    let unused = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = unused.local_addr().unwrap().to_string();
    drop(unused);
    assert!(!healthcheck(&addr, "healthcheck").await);
}
