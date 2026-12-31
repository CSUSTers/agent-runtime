//! CONNECT tunnels, from the proxy in the sandbox to a server.
#![cfg(target_os = "linux")]

#[path = "support/broker.rs"]
mod broker;
#[path = "support/proxy.rs"]
mod proxy;
#[path = "support/sandbox.rs"]
mod sandbox;
#[path = "support/tls.rs"]
mod tls;

use agent_runtime::{
    exec::{RlimitSpec, install_exec_fds},
    fetch_broker::{BrokerConfig, ConfigError},
    fetch_protocol::{
        BrokerFrame, ClientFrame, ErrorCode, FetchRequestHead, read_broker_frame,
        write_client_frame,
    },
    sandbox::namespace::ensure_anchored_jail_dir,
};
use broker::{Broker, request};
use bytes::Bytes;
use proxy::Command;
use std::{
    net::SocketAddr,
    os::fd::AsRawFd as _,
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tls::Authority;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream},
    net::{TcpListener, TcpStream},
};

const POLICIES: &str = r#"{"policies": {
    "public": {},
    "closed": {"allow_hosts": ["git.example"]},
    "tunnel": {
        "allow_hosts": ["git.example", "git.example:22", "10-0-0-1.private.example"],
        "allow_connect": true
    }
}}"#;

fn load(policies: &str, settings: &[(&str, &str)]) -> Result<BrokerConfig, ConfigError> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("policies.json");
    std::fs::write(&path, policies).unwrap();
    let mut settings = settings.to_vec();
    settings.push(("AGENT_FETCH_POLICY_FILE", path.to_str().unwrap()));
    broker::try_config(&settings)
}

fn connect(target: &str) -> FetchRequestHead {
    FetchRequestHead {
        declared_body_bytes: None,
        ..request("CONNECT", &format!("https://{target}/"))
    }
}

/// Sends everything back until the client closes its side. Reports each connection that is over.
async fn echo_server() -> (SocketAddr, tokio::sync::mpsc::UnboundedReceiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (closed, receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let closed = closed.clone();
            tokio::spawn(async move {
                let (mut reader, mut writer) = stream.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
                let _ = closed.send(());
            });
        }
    });
    (address, receiver)
}

#[test]
fn tunnels_need_a_list_of_hosts() {
    let policies = r#"{"policies": {"a": {"allow_connect": true}}}"#;
    let error = load(policies, &[]).unwrap_err().to_string();
    assert!(error.contains("allow_connect needs allow_hosts"), "{error}");
}

#[tokio::test]
async fn only_port_443_of_listed_hosts_is_reachable_and_only_if_the_policy_says_so() {
    let (server, _closed) = echo_server().await;
    for (policy, target, detail) in [
        ("public", "git.example:443", "does not allow tunnels"),
        ("closed", "git.example:443", "does not allow tunnels"),
        ("tunnel", "git.example:22", "only possible to port 443"),
        ("tunnel", "other.example:443", "does not allow the host"),
        (
            "tunnel",
            "10-0-0-1.private.example:443",
            "restricted address",
        ),
    ] {
        let mut broker = Broker::new(load(POLICIES, &[]).unwrap(), []).with_local_server(server);
        if policy != "public" {
            broker = broker.with_policy(policy);
        }
        let (mut client, session) = broker.send(connect(target), 1024 * 1024).await;
        // DNS can reject a CONNECT after Continue, before the client sends any tunnel data.
        session.await.unwrap();
        let mut frame = read_broker_frame(&mut client).await.unwrap();
        if frame == BrokerFrame::Continue {
            frame = read_broker_frame(&mut client).await.unwrap();
        }
        assert_eq!(error_code(frame), ErrorCode::Policy, "{policy} {target}");
        let audit = broker.audit.lock().unwrap();
        let reason = audit[1]["rejection_detail"].as_str().unwrap();
        assert!(reason.contains(detail), "{policy} {target}: {reason}");
        assert_eq!(broker.broker.metrics().connector_calls, 0);
    }
}

/// Opens a tunnel to the echo server as the runtime.
async fn open(broker: &Broker) -> (DuplexStream, tokio::task::JoinHandle<()>) {
    let (mut client, session) = broker.send(connect("git.example:443"), 1024 * 1024).await;
    assert_eq!(
        read_broker_frame(&mut client).await.unwrap(),
        BrokerFrame::Continue
    );
    let head = read_broker_frame(&mut client).await.unwrap();
    assert!(matches!(head, BrokerFrame::ResponseHead(_)), "{head:?}");
    (client, session)
}

async fn send(client: &mut DuplexStream, bytes: usize) {
    let chunk = ClientFrame::BodyChunk(Bytes::from(vec![b'x'; bytes]));
    write_client_frame(client, &chunk).await.unwrap();
}

/// Reads up to the last frame and returns the number of bytes before it.
async fn receive(client: &mut DuplexStream) -> (usize, BrokerFrame) {
    let mut received = 0;
    loop {
        match read_broker_frame(client).await.unwrap() {
            BrokerFrame::ResponseChunk(chunk) => received += chunk.len(),
            last => return (received, last),
        }
    }
}

fn error_code(frame: BrokerFrame) -> ErrorCode {
    match frame {
        BrokerFrame::Error(error) => error.code,
        frame => panic!("the tunnel should be interrupted: {frame:?}"),
    }
}

#[tokio::test]
async fn a_tunnel_carries_both_directions_and_is_recorded() {
    let (server, _closed) = echo_server().await;
    let broker = Broker::new(load(POLICIES, &[]).unwrap(), [])
        .with_policy("tunnel")
        .with_local_server(server);
    let (mut client, session) = open(&broker).await;
    for _ in 0..2 {
        send(&mut client, 1000).await;
        let answer = read_broker_frame(&mut client).await.unwrap();
        assert!(
            matches!(answer, BrokerFrame::ResponseChunk(_)),
            "{answer:?}"
        );
    }
    write_client_frame(&mut client, &ClientFrame::BodyEnd)
        .await
        .unwrap();
    let (_, last) = receive(&mut client).await;
    let BrokerFrame::ResponseEnd(end) = last else {
        panic!("{last:?}");
    };
    assert_eq!(end.body_bytes, 2000);
    session.await.unwrap();

    let audit = broker.audit.lock().unwrap();
    assert_eq!(audit[0]["method"], "CONNECT");
    assert_eq!(audit[1]["final_origin"], "https://git.example");
    assert_eq!(audit[1]["approved_ip"], "8.8.8.8");
    assert_eq!(audit[1]["connected_ip"], "127.0.0.1");
    assert_eq!(audit[1]["request_body_bytes"], 2000);
    assert_eq!(audit[1]["network_bytes"], 2000);
}

#[tokio::test]
async fn a_tunnel_has_limits() {
    let (server, mut closed) = echo_server().await;
    for (setting, code) in [
        (
            ("AGENT_FETCH_REQUEST_BODY_MAX_BYTES", "1500"),
            ErrorCode::Policy,
        ),
        (
            ("AGENT_FETCH_RESPONSE_DECODED_MAX_BYTES", "1500"),
            ErrorCode::Policy,
        ),
        (
            ("AGENT_FETCH_RESPONSE_NETWORK_MAX_BYTES", "1500"),
            ErrorCode::Policy,
        ),
        (
            ("AGENT_FETCH_TUNNEL_IDLE_TIMEOUT_MS", "200"),
            ErrorCode::Timeout,
        ),
        (("AGENT_FETCH_TOTAL_TIMEOUT_MS", "300"), ErrorCode::Timeout),
    ] {
        let broker = Broker::new(load(POLICIES, &[setting]).unwrap(), [])
            .with_policy("tunnel")
            .with_local_server(server);
        let (mut client, session) = open(&broker).await;
        send(&mut client, 1000).await;
        send(&mut client, 1000).await;
        let (_, last) = receive(&mut client).await;
        assert_eq!(error_code(last), code, "{setting:?}");
        session.await.unwrap();
        closed.recv().await.unwrap();
    }
}

#[tokio::test]
async fn traffic_keeps_a_tunnel_open_beyond_the_idle_timeout() {
    let (server, _closed) = echo_server().await;
    let idle = ("AGENT_FETCH_TUNNEL_IDLE_TIMEOUT_MS", "300");
    let broker = Broker::new(load(POLICIES, &[idle]).unwrap(), [])
        .with_policy("tunnel")
        .with_local_server(server);
    let (mut client, session) = open(&broker).await;
    for _ in 0..6 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        send(&mut client, 10).await;
        let answer = read_broker_frame(&mut client).await.unwrap();
        assert!(
            matches!(answer, BrokerFrame::ResponseChunk(_)),
            "{answer:?}"
        );
    }
    let started = std::time::Instant::now();
    assert_eq!(error_code(receive(&mut client).await.1), ErrorCode::Timeout);
    assert!(started.elapsed() >= Duration::from_millis(200));
    session.await.unwrap();
}

/// Runs a program below `fetch proxy`. The broker serves its tunnels until it has ended.
async fn run(command: &Command, broker: &Broker, mut program: tokio::process::Command) -> Output {
    let child = program.spawn().unwrap().wait_with_output();
    tokio::pin!(child);
    let mut sessions = Vec::new();
    let output = loop {
        tokio::select! {
            output = &mut child => break output.unwrap(),
            session = command.broker.accept() => {
                sessions.push(broker.serve(session.unwrap().0));
            }
        }
    };
    for session in sessions {
        session.await.unwrap();
    }
    output
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Asks the proxy for a tunnel, with the first bytes for the server in the same packet.
const CLIENT: &str = r#"
    exec 3<>/dev/tcp/127.0.0.1/${HTTPS_PROXY##*:}
    printf 'CONNECT %s HTTP/1.1\r\nhost: x\r\n\r\nhello' "$1" >&3
"#;

fn client(command: &Command, target: &str, script: &str) -> tokio::process::Command {
    let script = format!("{CLIENT}{script}");
    command.fetch(&["proxy", "--", "bash", "-c", &script, "client", target])
}

#[tokio::test]
async fn the_proxy_connects_or_says_why_not() {
    let (server, mut closed) = echo_server().await;
    let broker = Broker::new(load(POLICIES, &[]).unwrap(), []).with_local_server(server);
    let broker = broker.with_policy("tunnel");
    let command = Command::with_tunnels("tunnel");

    let script = "read -r line <&3; echo \"$line\"; read -r line <&3; head -c 5 <&3; exit 7";
    let echo = client(&command, "git.example:443", script);
    let output = run(&command, &broker, echo).await;
    assert_eq!(output.status.code(), Some(7), "{}", text(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout, "HTTP/1.1 200 Connection established\r\nhello");
    closed.recv().await.unwrap();

    let refused = client(&command, "other.example:443", "cat <&3");
    let output = run(&command, &broker, refused).await;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(stdout.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{stdout}");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    for text in [stdout, stderr] {
        assert!(text.contains("does not allow the host"), "{text}");
    }

    let (_, closed) = std::io::pipe().unwrap();
    let mut refused = client(&command, "other.example:443", "cat <&3");
    refused.stderr(closed);
    let output = run(&command, &broker, refused).await;
    let answer = text(&output);
    assert!(answer.starts_with("HTTP/1.1 403 Forbidden\r\n"), "{answer}");
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn tunnels_are_refused_outside_of_the_namespace_sandbox() {
    let broker = Broker::new(load(POLICIES, &[]).unwrap(), []).with_policy("tunnel");
    let command = Command::with_policy("tunnel");
    let refused = client(&command, "git.example:443", "cat <&3");
    let output = run(&command, &broker, refused).await;
    assert!(
        text(&output).contains("502 Bad Gateway"),
        "{}",
        text(&output)
    );
    assert!(
        text(&output).contains("namespace sandbox"),
        "{}",
        text(&output)
    );
    assert!(broker.audit.lock().unwrap().is_empty());
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn an_open_tunnel_ends_with_its_command() {
    let (server, mut closed) = echo_server().await;
    let broker = Broker::new(load(POLICIES, &[]).unwrap(), []).with_local_server(server);
    let broker = broker.with_policy("tunnel");
    let command = Command::with_tunnels("tunnel");
    let script = "read -r line <&3; echo \"$line\"; exec cat <&3";
    let mut child = client(&command, "git.example:443", script).spawn().unwrap();
    let session = broker.serve(command.broker.accept().await.unwrap().0);
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let line = lines.next_line().await.unwrap().unwrap();
    assert!(line.contains("200"), "{line}");

    command.launch.lifecycle.revoke_and_wait().await.unwrap();
    session.await.unwrap();
    closed.recv().await.unwrap();
    let audit = broker.audit.lock().unwrap();
    assert_eq!(audit.len(), 2);
    assert!(audit[1]["cancellation_reason"].is_string(), "{}", audit[1]);
}

#[tokio::test]
async fn the_proxy_behaves_like_the_command_that_it_runs() {
    let broker = Broker::new(load(POLICIES, &[]).unwrap(), []);
    let command = Command::with_tunnels("tunnel");
    let plain = r#"exec 3<>/dev/tcp/127.0.0.1/${https_proxy##*:}
        printf 'GET http://git.example/ HTTP/1.1\r\n\r\n' >&3; cat <&3"#;
    for (arguments, code, expected) in [
        (&["bash", "-c", "exit 3"][..], 3, ""),
        (&["bash", "-c", "kill -TERM $$"], 128 + libc::SIGTERM, ""),
        (&["bash", "-c", plain], 0, "501 Not Implemented"),
        (&["/missing/program"], 70, "cannot run /missing/program"),
        (&[], 2, "usage: fetch proxy"),
    ] {
        let mut program = command.fetch(&["proxy", "--"]);
        program.args(arguments);
        let output = run(&command, &broker, program).await;
        assert_eq!(output.status.code(), Some(code), "{}", text(&output));
        assert!(text(&output).contains(expected), "{}", text(&output));
    }
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

/// Serves the files of a directory over HTTPS, which is enough for `git clone`.
async fn file_server(authority: &Authority, directory: &Path) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let acceptor = authority.acceptor(&["git.example"]);
    let directory = directory.to_path_buf();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (acceptor, directory) = (acceptor.clone(), directory.clone());
            tokio::spawn(async move {
                if let Ok(stream) = acceptor.accept(stream).await {
                    let _ = serve_files(stream, &directory).await;
                }
            });
        }
    });
    address
}

async fn serve_files(
    stream: tokio_rustls::server::TlsStream<TcpStream>,
    directory: &Path,
) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    loop {
        let mut request = String::new();
        stream.read_line(&mut request).await?;
        let mut line = String::new();
        while line != "\r\n" {
            line.clear();
            if stream.read_line(&mut line).await? == 0 {
                return Ok(());
            }
        }
        let path = request.split([' ', '?']).nth(1).unwrap_or_default();
        let file = std::fs::read(directory.join(path.trim_start_matches('/')));
        let status = if file.is_ok() {
            "200 OK"
        } else {
            "404 Not Found"
        };
        let body = file.unwrap_or_default();
        let head = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&body).await?;
        stream.flush().await?;
    }
}

fn git(directory: &Path, arguments: &[&str]) {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(output.status.success(), "{arguments:?}: {}", text(&output));
}

/// `repository.git` in the directory, on a server with a certificate from `ca.pem` next to it.
/// `None` after a visible notice if there is no git.
async fn git_server(directory: &Path) -> Option<SocketAddr> {
    let version = std::process::Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .status();
    if version.is_err() {
        sandbox::skip("git is not installed");
        return None;
    }
    let source = directory.join("source");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "--quiet"]);
    std::fs::write(source.join("file"), "through the tunnel").unwrap();
    git(&source, &["add", "file"]);
    git(&source, &["commit", "--quiet", "-m", "first"]);
    let bare = ["clone", "--quiet", "--bare", "source", "repository.git"];
    git(directory, &bare);
    git(&directory.join("repository.git"), &["update-server-info"]);

    let authority = Authority::new();
    std::fs::write(directory.join("ca.pem"), &authority.pem).unwrap();
    Some(file_server(&authority, directory).await)
}

#[tokio::test]
async fn git_clones_a_repository_through_the_proxy() {
    let directory = tempfile::tempdir().unwrap();
    let Some(server) = git_server(directory.path()).await else {
        return;
    };
    let broker = Broker::new(load(POLICIES, &[]).unwrap(), []).with_local_server(server);
    let broker = broker.with_policy("tunnel");
    let command = Command::with_tunnels("tunnel");
    let clone = |host: &str, target: &str| {
        let url = format!("https://{host}/repository.git");
        let mut program = command.fetch(&["proxy", "--", "git", "clone", &url, target]);
        program
            .current_dir(directory.path())
            .env("GIT_SSL_CAINFO", directory.path().join("ca.pem"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        program
    };

    let output = run(&command, &broker, clone("git.example", "copy")).await;
    assert!(output.status.success(), "{}", text(&output));
    let file = std::fs::read_to_string(directory.path().join("copy/file")).unwrap();
    assert_eq!(file, "through the tunnel");

    let output = run(&command, &broker, clone("other.example", "other")).await;
    assert_eq!(output.status.code(), Some(128), "{}", text(&output));
    assert!(
        text(&output).contains("does not allow the host"),
        "{}",
        text(&output)
    );
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn git_clones_a_repository_in_the_namespace_sandbox() {
    if !sandbox::namespace_available() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let Some(server) = git_server(root).await else {
        return;
    };
    let broker = Broker::new(load(POLICIES, &[]).unwrap(), []).with_local_server(server);
    let broker = broker.with_policy("tunnel");
    let command = Command::with_tunnels("tunnel");

    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let program = Path::new(env!("CARGO_BIN_EXE_fetch"));
    sandbox::copy_program(program, &workspace.join("fetch"));
    std::fs::copy(root.join("ca.pem"), workspace.join("ca.pem")).unwrap();
    std::fs::write(root.join("cgroup.procs"), "").unwrap();
    ensure_anchored_jail_dir(root, "workspace", "tunnel").unwrap();
    let script = "export GIT_SSL_CAINFO=/workspace/ca.pem
        ./fetch proxy -- git clone https://git.example/repository.git copy";
    let spec = serde_json::json!({
        "sandbox": {
            "kind": "namespace",
            "workspace_root_host": root,
            "namespace_storage_key": "workspace",
            "command_id": "tunnel",
            "workspace_host": workspace,
            "skills_host": null,
            "skills_dotenv_masks": [],
            "readonly_paths": [],
            "landlock": "auto",
        },
        "cgroup_procs": root.join("cgroup.procs"),
        "program": "/bin/bash",
        "args": ["-lc", script],
        "cwd": "/workspace",
        "env": command.launch.environment,
        "rlimits": RlimitSpec::approved_defaults(),
    });
    let config = root.join("exec.json");
    std::fs::write(&config, spec.to_string()).unwrap();
    let config = std::fs::File::open(config).unwrap();
    let control = command.launch.control_source.try_clone().unwrap();
    let (_status, status_writer) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut program = tokio::process::Command::new(env!("CARGO_BIN_EXE_agent-runtime-exec"));
    program
        .args(["--config-fd", "3"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        program.pre_exec(move || {
            install_exec_fds(
                config.as_raw_fd(),
                control.as_raw_fd(),
                status_writer.as_raw_fd(),
            )
        });
    }
    let output = run(&command, &broker, program).await;
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let file = std::fs::read_to_string(workspace.join("copy/file")).unwrap();
    assert_eq!(file, "through the tunnel");
}
