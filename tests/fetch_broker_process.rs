#![cfg(target_os = "linux")]

#[path = "support/broker_process.rs"]
mod broker_process;
#[path = "support/private_address.rs"]
mod private_address;
#[path = "support/sandbox.rs"]
mod sandbox;

use agent_runtime::{
    config::FetchClaimLimits,
    fetch_protocol::{
        AuthMetadata, BrokerFrame, ClientFrame, ClientHello, ErrorCode, FETCH_PROTOCOL_VERSION,
        FetchRequestHead, SecretString, read_broker_frame, write_client_frame,
    },
    runtime_security::RuntimeFetchSecurity,
};
use broker_process::{KEY, broker_command, connect};
use private_address::private_address;
use serde_json::json;
use std::{
    io::{Read as _, Write as _},
    net::TcpListener,
    path::Path,
    process::{Child, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant, SystemTime},
};

const MIB: usize = 1024 * 1024;

/// `None` after a visible notice if the test cannot run.
fn start(directory: &Path, overrides: &[(&str, &str)]) -> Option<Child> {
    let mut command = broker_command(directory)?;
    command
        .envs(overrides.iter().copied())
        .stderr(Stdio::piped());
    Some(command.spawn().unwrap())
}

fn runtime(socket: &Path, key: &[u8]) -> RuntimeFetchSecurity {
    let limits = FetchClaimLimits {
        protocol_version: FETCH_PROTOCOL_VERSION,
        policy_version: "test".to_string(),
        max_concurrency: 2,
        max_requests: 20,
        max_request_bytes: 1024,
        max_response_bytes: 32 * MIB as u64,
    };
    RuntimeFetchSecurity::new(socket, key, limits).unwrap()
}

/// Ends the broker and returns its log.
fn stop(mut broker: Child) -> String {
    unsafe { libc::kill(broker.id() as libc::pid_t, libc::SIGTERM) };
    let mut log = String::new();
    let mut stderr = broker.stderr.take().unwrap();
    stderr.read_to_string(&mut log).unwrap();
    assert!(broker.wait().unwrap().success(), "{log}");
    log
}

#[tokio::test]
async fn the_log_tells_the_limits_and_why_a_runtime_is_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let Some(broker) = start(directory.path(), &[("AGENT_FETCH_MAX_REQUESTS", "7")]) else {
        return;
    };
    let socket = directory.path().join("socket");
    drop(connect(&socket));
    let probe = async |key| runtime(&socket, key).probe().await;
    let warning = probe(KEY).await.unwrap();
    assert_eq!(warning, "AGENT_FETCH_MAX_REQUESTS is 7, the runtime has 20");
    for _ in 0..3 {
        let error = probe(b"another key that is long enough for it").await;
        let error = error.unwrap_err().to_string();
        assert!(error.contains("different keys"), "{error}");
    }

    let log = stop(broker);
    let started = log.lines().find(|line| line.contains("listens on"));
    let started = started.unwrap_or_else(|| panic!("{log}"));
    assert!(started.contains(env!("CARGO_PKG_VERSION")), "{log}");
    assert!(started.contains("policy version test"), "{log}");
    assert!(started.contains("AGENT_FETCH_MAX_REQUESTS=7"), "{log}");
    assert_eq!(log.matches("different keys").count(), 1, "{log}");
}

#[test]
fn a_broker_that_ends_late_leaves_the_socket_of_the_next_one() {
    use std::os::unix::fs::MetadataExt as _;

    let directory = tempfile::tempdir().unwrap();
    let Some(old) = start(directory.path(), &[]) else {
        return;
    };
    let socket = directory.path().join("socket");
    drop(connect(&socket));
    let inode = || std::fs::metadata(&socket).map_or(0, |metadata| metadata.ino());
    let of_the_old_one = inode();
    let next = start(directory.path(), &[]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while [0, of_the_old_one].contains(&inode()) {
        assert!(Instant::now() < deadline, "the next broker does not start");
        std::thread::sleep(Duration::from_millis(10));
    }

    stop(old);
    drop(connect(&socket));
    stop(next);
    assert!(!socket.exists());
}

/// The token that a runtime with this key gives a new command.
fn token(socket: &Path, key: &[u8]) -> SecretString {
    static COMMANDS: AtomicU32 = AtomicU32::new(0);
    let command = COMMANDS.fetch_add(1, Ordering::Relaxed);
    let security = runtime(socket, key);
    let lifetime = Duration::from_secs(10);
    security
        .issue_for_command(
            "namespace",
            "run",
            format!("command-{command}"),
            "public",
            lifetime,
            SystemTime::now(),
        )
        .unwrap()
        .token
}

/// Connects like a runtime does for a command, up to the answer to the token.
async fn authenticate(socket: &Path, token: SecretString) -> (tokio::net::UnixStream, BrokerFrame) {
    let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
    let hello = ClientFrame::Hello(ClientHello {
        protocol_version: FETCH_PROTOCOL_VERSION,
    });
    write_client_frame(&mut stream, &hello).await.unwrap();
    read_broker_frame(&mut stream).await.unwrap();
    let auth = ClientFrame::Auth(AuthMetadata {
        protocol_version: FETCH_PROTOCOL_VERSION,
        token,
        credentials: Default::default(),
    });
    write_client_frame(&mut stream, &auth).await.unwrap();
    let answer = read_broker_frame(&mut stream).await.unwrap();
    (stream, answer)
}

/// Whether the broker accepts the commands of a runtime with this key.
async fn accepts_command(socket: &Path, key: &[u8]) -> bool {
    matches!(
        authenticate(socket, token(socket, key)).await.1,
        BrokerFrame::Authenticated
    )
}

#[tokio::test]
async fn runtimes_can_change_the_key_after_the_broker() {
    const NEW_KEY: &[u8] = b"the next key for the broker, also long enough";
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name).to_str().unwrap().to_string();
    let (new_key, old_key, socket) = (path("new"), path("old"), path("socket"));
    std::fs::write(&new_key, NEW_KEY).unwrap();
    std::fs::write(&old_key, KEY).unwrap();
    let key = ("AGENT_FETCH_HMAC_KEY_FILE", new_key.as_str());
    let previous = ("AGENT_FETCH_HMAC_PREVIOUS_KEY_FILE", old_key.as_str());

    for (settings, old_key_works) in [(&[key, previous][..], true), (&[key], false)] {
        let Some(broker) = start(directory.path(), settings) else {
            return;
        };
        let socket = Path::new(&socket);
        drop(connect(socket));
        for (key, works) in [
            (NEW_KEY, true),
            (KEY, old_key_works),
            (b"a key that the broker has never had".as_slice(), false),
        ] {
            assert_eq!(runtime(socket, key).probe().await.is_ok(), works);
            assert_eq!(accepts_command(socket, key).await, works);
        }
        let log = stop(broker);
        assert_eq!(
            log.contains("AGENT_FETCH_HMAC_PREVIOUS_KEY_FILE"),
            old_key_works
        );
    }
}

#[test]
fn a_full_disk_for_the_log_does_not_stop_the_broker() {
    let directory = tempfile::tempdir().unwrap();
    let Some(mut command) = broker_command(directory.path()) else {
        return;
    };
    let full = || std::fs::File::create("/dev/full").unwrap();
    // This is a warning at the start.
    command.env("AGENT_FETCH_UNKNOWN", "1");
    let mut broker = command.stderr(full()).spawn().unwrap();
    drop(connect(&directory.path().join("socket")));
    unsafe { libc::kill(broker.id() as libc::pid_t, libc::SIGTERM) };
    assert!(broker.wait().unwrap().success());

    command.env("AGENT_FETCH_MAX_REQUESTS", "none");
    let status = command.stderr(full()).status().unwrap();
    assert_eq!(status.code(), Some(69));
}

#[test]
fn a_failed_start_names_the_path_and_the_system_error() {
    for (variable, reason) in [
        ("AGENT_FETCH_AUDIT_PATH", "audit"),
        ("AGENT_FETCH_SOCKET", "socket"),
        ("AGENT_FETCH_HMAC_KEY_FILE", "HMAC_KEY_FILE: "),
        ("AGENT_FETCH_HMAC_PREVIOUS_KEY_FILE", "PREVIOUS_KEY_FILE: "),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing/file");
        let path = path.to_str().unwrap();
        let Some(mut broker) = start(directory.path(), &[(variable, path)]) else {
            return;
        };
        let mut log = String::new();
        let mut stderr = broker.stderr.take().unwrap();
        stderr.read_to_string(&mut log).unwrap();
        assert_eq!(broker.wait().unwrap().code(), Some(69), "{log}");
        assert!(log.contains(reason), "{log}");
        assert!(log.contains(path), "{log}");
        assert!(log.contains("os error 2"), "{log}");
    }
}

#[test]
fn broker_writes_its_counters_to_the_log_at_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let slots = ("AGENT_FETCH_PRE_AUTH_CONNECTIONS", "1");
    let Some(broker) = start(directory.path(), &[slots]) else {
        return;
    };
    let path = |name: &str| directory.path().join(name);

    // The first connection occupies the only slot, so the broker turns the second one away.
    let first = connect(&path("socket"));
    let mut second = connect(&path("socket"));
    assert_eq!(second.read(&mut [0]).unwrap(), 0);
    drop(first);
    let log = stop(broker);
    assert!(
        log.contains("warning: AGENT_FETCH_DENY_CIDRS is empty"),
        "{log}"
    );
    let counters = log
        .lines()
        .filter_map(|line| line.strip_prefix("agent-fetch-broker: counters "))
        .next_back()
        .unwrap_or_else(|| panic!("no counters in {log}"));
    let counters: serde_json::Value = serde_json::from_str(counters).unwrap();
    assert_eq!(counters["rejected_pre_auth"], 1, "{log}");
}

/// Sends a request over an authenticated connection and returns the answer to it.
async fn request(stream: &mut tokio::net::UnixStream, url: &str) -> BrokerFrame {
    let request = FetchRequestHead {
        protocol_version: FETCH_PROTOCOL_VERSION,
        method: "GET".to_string(),
        url: url.to_string(),
        headers: Vec::new(),
        follow: false,
        check_status: false,
        timeout_ms: None,
        declared_body_bytes: Some(0),
    };
    let request = ClientFrame::Request(request);
    write_client_frame(stream, &request).await.unwrap();
    let answer = read_broker_frame(stream).await.unwrap();
    // This fails if the broker has already refused the request.
    let _ = write_client_frame(stream, &ClientFrame::BodyEnd).await;
    answer
}

#[tokio::test]
async fn the_log_tells_why_requests_fail_but_neither_the_token_nor_the_url() {
    for (setting, reason) in [
        (
            ("AGENT_FETCH_MAX_REQUESTS", "1"),
            "quota rejected a request: the command has used all",
        ),
        (
            ("AGENT_FETCH_AUDIT_PATH", "/dev/full"),
            "audit record cannot be written: No space left on device",
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let Some(broker) = start(directory.path(), &[setting]) else {
            return;
        };
        let socket = directory.path().join("socket");
        drop(connect(&socket));
        let token = token(&socket, KEY);
        for _ in 0..3 {
            let (mut stream, _) = authenticate(&socket, token.clone()).await;
            let mut answer = request(&mut stream, "http://10.0.0.1/some/path").await;
            if answer == BrokerFrame::Continue {
                answer = read_broker_frame(&mut stream).await.unwrap();
            }
            assert!(matches!(answer, BrokerFrame::Error(_)), "{answer:?}");
        }

        let log = stop(broker);
        assert_eq!(log.matches(reason).count(), 1, "{log}");
        let token = serde_json::to_value(&token).unwrap();
        for private in [token.as_str().unwrap(), "10.0.0.1", "some/path"] {
            assert!(!log.contains(private), "{log}");
        }
    }
}

/// Starts a request whose host name is never resolved, because the name server does not answer.
async fn start_request(
    directory: &Path,
    settings: &[(&str, &str)],
) -> Option<(Child, tokio::net::UnixStream, tokio::net::UdpSocket)> {
    let name_server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = name_server.local_addr().unwrap().to_string();
    let mut settings = settings.to_vec();
    settings.push(("AGENT_FETCH_DNS_SERVERS", &address));
    let broker = start(directory, &settings)?;
    let socket = directory.join("socket");
    drop(connect(&socket));
    let (mut stream, _) = authenticate(&socket, token(&socket, KEY)).await;
    let answer = request(&mut stream, "https://public.example/").await;
    assert_eq!(answer, BrokerFrame::Continue);
    Some((broker, stream, name_server))
}

fn completion(directory: &Path) -> serde_json::Value {
    let audit = std::fs::read_to_string(directory.join("audit.jsonl")).unwrap();
    let last = audit.lines().last().unwrap();
    let record: serde_json::Value = serde_json::from_str(last).unwrap();
    assert_eq!(record["event"], "completion", "{audit}");
    record
}

#[tokio::test]
async fn shutdown_ends_a_request_and_says_so_in_the_audit() {
    let directory = tempfile::tempdir().unwrap();
    let slow = ("AGENT_FETCH_DNS_TIMEOUT_MS", "10000");
    let Some((broker, mut stream, name_server)) = start_request(directory.path(), &[slow]).await
    else {
        return;
    };
    tokio::time::timeout(Duration::from_secs(10), name_server.recv(&mut [0; 512]))
        .await
        .expect("the name server was not asked")
        .unwrap();
    let stopped = Instant::now();
    stop(broker);
    assert!(stopped.elapsed() < Duration::from_secs(4));
    read_broker_frame(&mut stream).await.unwrap_err();
    let record = completion(directory.path());
    assert_eq!(record["cancellation_reason"], "broker_shutdown");
}

#[tokio::test]
async fn a_name_server_that_does_not_answer_is_a_timeout_and_not_asked_again() {
    let directory = tempfile::tempdir().unwrap();
    let quick = ("AGENT_FETCH_DNS_TIMEOUT_MS", "300");
    let Some((broker, mut stream, name_server)) = start_request(directory.path(), &[quick]).await
    else {
        return;
    };
    let answer = read_broker_frame(&mut stream).await.unwrap();
    assert!(
        matches!(&answer, BrokerFrame::Error(error) if error.code == ErrorCode::Timeout),
        "{answer:?}"
    );
    let log = stop(broker);
    assert!(log.contains("\"resolver_calls\":1"), "{log}");
    drop(name_server);
    let record = completion(directory.path());
    assert_eq!(record["rejection_reason"], "timeout");
}

#[tokio::test]
async fn the_memory_for_decompressing_goes_back_to_the_system() {
    let Some(address) = private_address() else {
        return sandbox::skip("this machine has no address in a private network");
    };
    let server = TcpListener::bind((address, 0)).unwrap();
    let port = server.local_addr().unwrap().port();
    // The broker needs a window of 16 MiB for this answer.
    let mut answer = b"HTTP/1.1 200 OK\r\ncontent-encoding: br\r\n\r\n".to_vec();
    brotli::CompressorWriter::new(&mut answer, 4096, 5, 24)
        .write_all(&vec![0; 17 * MIB])
        .unwrap();
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(&answer);
        }
    });
    let directory = tempfile::tempdir().unwrap();
    let policies = directory.path().join("policies.json");
    let cidr = format!("{address}/32");
    let target = json!({"host": address.to_string(), "port": port, "cidrs": [cidr]});
    let public = json!({"policies": {"public": {"private_targets": [target]}}});
    std::fs::write(&policies, public.to_string()).unwrap();
    let policies = ("AGENT_FETCH_POLICY_FILE", policies.to_str().unwrap());
    let Some(broker) = start(directory.path(), &[policies]) else {
        return;
    };
    let socket = directory.path().join("socket");
    drop(connect(&socket));

    for _ in 0..3 {
        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let (socket, url) = (socket.clone(), format!("http://{address}:{port}/"));
            requests.spawn(async move {
                let (mut stream, _) = authenticate(&socket, token(&socket, KEY)).await;
                let answer = request(&mut stream, &url).await;
                assert_eq!(answer, BrokerFrame::Continue);
                let mut bytes = 0;
                loop {
                    match read_broker_frame(&mut stream).await.unwrap() {
                        BrokerFrame::ResponseHead(_) => {}
                        BrokerFrame::ResponseChunk(chunk) => bytes += chunk.len(),
                        end => return (bytes, end),
                    }
                }
            });
        }
        for (bytes, end) in requests.join_all().await {
            assert_eq!(bytes, 17 * MIB, "{end:?}");
        }
    }
    let status = std::fs::read_to_string(format!("/proc/{}/status", broker.id())).unwrap();
    stop(broker);
    let resident = status.lines().find_map(|line| line.strip_prefix("VmRSS:"));
    let resident = resident.unwrap().trim().trim_end_matches(" kB");
    let resident = resident.parse::<usize>().unwrap();
    assert!(resident < 64 * 1024, "{resident} kB");
}
