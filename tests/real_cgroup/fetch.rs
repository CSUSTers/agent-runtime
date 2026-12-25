//! `fetch` in commands of the HTTP interface, with the real broker process.
#[path = "../support/broker_process.rs"]
mod broker_process;
#[path = "../support/private_address.rs"]
mod private_address;

use super::{cgroup_root, post, runtime_state, supervisor};
use crate::sandbox::skip;
use agent_runtime::{
    config::FetchClaimLimits, exec::ReadonlyPath, fetch_protocol::FETCH_PROTOCOL_VERSION,
    runtime_fetch_proxy::RuntimeFetchProxy, runtime_security::RuntimeFetchSecurity,
};
use broker_process::{KEY, broker_command};
use private_address::private_address;
use serde_json::{Value, json};
use std::{
    io::{Read as _, Write as _},
    net::{Ipv4Addr, TcpListener},
    process::Child,
};

struct Broker(Child);

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Answers every request with the same text.
fn serve(listener: TcpListener) {
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\ncontent-length: 15\r\nconnection: close\r\n\r\nfrom the server",
            );
        }
    });
}

async fn bash(app: &axum::Router, command: &str, policy: Option<&str>) -> Value {
    let request = json!({"command": command, "fetch_policy": policy});
    let output = post(app, "/v1/bash", request).await;
    assert_eq!(output["termination"], "exited", "{output}");
    output
}

#[tokio::test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
async fn commands_use_fetch_with_the_real_broker() {
    let directory = tempfile::tempdir().unwrap();
    let directory = directory.path();
    let Some(mut broker) = broker_command(directory) else {
        return;
    };
    let address = private_address().unwrap_or(Ipv4Addr::new(10, 0, 0, 1));
    let server = TcpListener::bind((address, 0)).ok();
    let port = server
        .as_ref()
        .map_or(9, |server| server.local_addr().unwrap().port());
    let policies = json!({"policies": {
        "public": {},
        "internal": {
            "allow_hosts": [],
            "private_targets": [
                {"host": address.to_string(), "port": port, "cidrs": [format!("{address}/32")]},
            ],
        },
        "tunnel": {"allow_hosts": ["git.example"], "allow_connect": true},
    }});
    let policy_file = directory.join("policies.json");
    std::fs::write(&policy_file, policies.to_string()).unwrap();
    broker.env("AGENT_FETCH_POLICY_FILE", policy_file);
    let _broker = Broker(broker.spawn().unwrap());
    let socket = directory.join("socket");
    broker_process::connect(&socket);

    let workspace = directory.join("workspaces");
    std::fs::create_dir(&workspace).unwrap();
    let supervisor = supervisor(
        &cgroup_root(),
        env!("CARGO_BIN_EXE_agent-runtime-exec").into(),
    );
    let mut state = runtime_state(&workspace, supervisor).await;
    let limits = FetchClaimLimits {
        protocol_version: FETCH_PROTOCOL_VERSION,
        policy_version: "test".to_string(),
        max_concurrency: 2,
        max_requests: 20,
        max_request_bytes: 1024,
        max_response_bytes: 1024,
    };
    let security = RuntimeFetchSecurity::new(socket, KEY, limits).unwrap();
    state.fetch_proxy = RuntimeFetchProxy::enabled(security, state.workspace_budget.clone());
    state.bash_sandbox.readonly_paths = vec![ReadonlyPath {
        host: env!("CARGO_BIN_EXE_fetch").into(),
        sandbox: "/opt/fetch".into(),
    }];
    let app = agent_runtime::app(state);

    let get = format!("/opt/fetch http://{address}:{port}/");
    let refused = bash(&app, &get, None).await;
    assert_eq!(refused["fetch_policy"], "public");
    assert_ne!(refused["exit_code"], 0, "{refused}");
    if let Some(server) = server {
        serve(server);
        let save = format!("{get} --output=saved && cat saved");
        for command in [&get, &save] {
            let output = bash(&app, command, Some("internal")).await;
            assert_eq!(output["exit_code"], 0, "{output}");
            assert!(
                output["stdout"]
                    .as_str()
                    .unwrap()
                    .contains("from the server")
            );
        }
        let exec = json!({"command": get, "fetch_policy": "internal"});
        let exec = post(&app, "/v1/exec", exec).await;
        assert_eq!(exec["fetch_policy"], "internal", "{exec}");
        let mut text = String::new();
        let mut read = json!({"exec_id": exec["exec_id"], "wait_ms": 10_000});
        loop {
            let output = post(&app, "/v1/exec/output", read.clone()).await;
            for chunk in output["chunks"].as_array().unwrap() {
                text.push_str(chunk["data"].as_str().unwrap());
            }
            if output["state"] == "exited" {
                assert_eq!(output["exit_code"], 0, "{output} {text}");
                break;
            }
            read["cursor"] = output["next_cursor"].clone();
        }
        assert_eq!(text, "from the server");
    } else {
        skip("this machine has no address in a private network");
    }

    // The proxy listens in the network of the sandbox, and the broker decides about the tunnel.
    let connect = |host: &str| {
        format!(
            "/opt/fetch proxy -- bash -c 'exec 3<>/dev/tcp/127.0.0.1/${{https_proxy##*:}}; \
             printf \"CONNECT {host}:443 HTTP/1.1\\r\\n\\r\\n\" >&3; cat <&3' 2>&1"
        )
    };
    for (policy, host, expected) in [
        ("tunnel", "other.example", "does not allow the host"),
        ("public", "git.example", "does not allow tunnels"),
        ("none", "git.example", "policy of this command is none"),
    ] {
        let output = bash(&app, &connect(host), Some(policy)).await;
        let text = output["stdout"].as_str().unwrap();
        assert!(text.contains(expected), "{policy}: {output}");
    }
    // This one is allowed and gets as far as the resolution of the name.
    let output = bash(&app, &connect("git.example"), Some("tunnel")).await;
    let text = output["stdout"].as_str().unwrap();
    assert!(!text.contains("does not allow"), "{output}");

    let audit = std::fs::read_to_string(directory.join("audit.jsonl")).unwrap();
    for policy in ["public", "tunnel"] {
        assert!(
            audit.contains(&format!("\"policy\":\"{policy}\"")),
            "{audit}"
        );
    }
}
