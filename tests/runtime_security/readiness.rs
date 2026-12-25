#[cfg(target_os = "linux")]
use agent_runtime::fetch_broker::FetchBroker;
use agent_runtime::{
    audit::{AuditStart, AuditWriter, JsonlAuditSink},
    fetch_auth::CommandIdentity,
    fetch_broker::{
        BodyStream, BrokerConfig, BrokerState, ConnectError, PeerCred, PinnedConnector,
        ResolveError, Resolver, ReviewedRequest, UpstreamResponse, serve_connection,
    },
    fetch_policy::ApprovedTarget,
    runtime_security::{RuntimeFetchSecurity, RuntimeSecurityError},
};
use std::{future::pending, io, net::IpAddr, sync::Arc};

const KEY: &[u8] = b"a sufficiently long runtime security test key";
const OTHER_KEY: &[u8] = b"a different sufficiently long security key";
const PEER: PeerCred = PeerCred {
    uid: 10001,
    gid: 10001,
};

#[tokio::test]
async fn broker_probe_requires_peer_credentials_hmac_policy_and_healthy_audit() {
    let protocol = agent_runtime::fetch_protocol::FETCH_PROTOCOL_VERSION;
    let stranger = PeerCred {
        uid: 10002,
        gid: PEER.gid,
    };
    assert_eq!(
        probe(PEER, KEY, protocol, "policy-v1", true).await,
        Ok(String::new())
    );
    for (result, reason) in [
        (
            probe(stranger, KEY, protocol, "policy-v1", true).await,
            "UID",
        ),
        (
            probe(PEER, OTHER_KEY, protocol, "policy-v1", true).await,
            "different keys",
        ),
        (
            probe(PEER, KEY, protocol, "policy-v2", true).await,
            "different policy versions",
        ),
        (
            probe(PEER, KEY, protocol + 1, "policy-v1", true).await,
            "protocol",
        ),
        (
            probe(PEER, KEY, protocol, "policy-v1", false).await,
            "audit log",
        ),
        // Somebody without the key does not learn about the rest.
        (
            probe(PEER, OTHER_KEY, protocol, "policy-v2", false).await,
            "different keys",
        ),
    ] {
        let error = result.unwrap_err().to_string();
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

#[tokio::test]
async fn the_probe_names_the_limits_that_only_the_broker_lowers() {
    let mut config = broker_config();
    config.max_requests = 10;
    let state = BrokerState::new(
        config,
        &[KEY],
        NoopResolver,
        NoopConnector,
        audit(true).await,
    );
    let security = RuntimeFetchSecurity::new("/unused.sock", KEY, super::limits()).unwrap();
    let (mut client, server) = tokio::io::duplex(16 * 1024);
    let session = serve_connection(server, PEER, Arc::new(state.unwrap()), pending());
    let (warning, session) = tokio::join!(security.probe_stream(&mut client), session);
    session.unwrap();
    assert_eq!(
        warning.unwrap(),
        "AGENT_FETCH_MAX_REQUESTS is 10, the runtime has 20"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn runtime_probe_uses_the_real_unix_peer_credential_path() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("broker.sock");
    let mut config = broker_config();
    config.socket_path = socket.clone();
    config.peer_uid = unsafe { libc::geteuid() };
    config.peer_gid = unsafe { libc::getegid() };
    let broker = FetchBroker::with_components(
        config,
        &[KEY],
        NoopResolver,
        NoopConnector,
        audit(true).await,
    )
    .unwrap();
    let server = tokio::spawn(async move { broker.serve().await });
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(socket.exists(), "broker did not bind its Unix socket");

    let security = RuntimeFetchSecurity::new(
        &socket,
        KEY,
        agent_runtime::config::FetchClaimLimits {
            protocol_version: agent_runtime::fetch_protocol::FETCH_PROTOCOL_VERSION,
            policy_version: "policy-v1".to_string(),
            max_concurrency: 2,
            max_requests: 20,
            max_request_bytes: 8 * 1024 * 1024,
            max_response_bytes: 32 * 1024 * 1024,
        },
    )
    .unwrap();
    security.probe().await.unwrap();
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

async fn probe(
    peer: PeerCred,
    runtime_key: &[u8],
    runtime_protocol: u16,
    runtime_policy: &str,
    audit_healthy: bool,
) -> Result<String, RuntimeSecurityError> {
    let state = Arc::new(
        BrokerState::new(
            broker_config(),
            &[KEY],
            NoopResolver,
            NoopConnector,
            audit(audit_healthy).await,
        )
        .unwrap(),
    );
    let (mut client, server) = tokio::io::duplex(16 * 1024);
    let task = tokio::spawn(serve_connection(server, peer, state, pending()));
    let security = RuntimeFetchSecurity::new(
        "/run/agent-fetch/broker.sock",
        runtime_key,
        agent_runtime::config::FetchClaimLimits {
            protocol_version: runtime_protocol,
            policy_version: runtime_policy.to_string(),
            max_concurrency: 2,
            max_requests: 20,
            max_request_bytes: 8 * 1024 * 1024,
            max_response_bytes: 32 * 1024 * 1024,
        },
    )
    .unwrap();
    let ready = security.probe_stream(&mut client).await;
    drop(client);
    task.await.unwrap().unwrap();
    ready
}

fn broker_config() -> BrokerConfig {
    let environment = std::collections::HashMap::from([
        ("AGENT_FETCH_SOCKET", "/unused.sock"),
        ("AGENT_FETCH_PEER_UID", "10001"),
        ("AGENT_FETCH_PEER_GID", "10001"),
        ("AGENT_FETCH_HMAC_KEY_FILE", "/unused.key"),
        ("AGENT_FETCH_DNS_SERVERS", "8.8.8.8:53"),
        ("AGENT_FETCH_AUDIT_PATH", "/unused.jsonl"),
        ("AGENT_FETCH_POLICY_VERSION", "policy-v1"),
    ]);
    BrokerConfig::from_env(|name| environment.get(name).map(ToString::to_string)).unwrap()
}

struct FixedAudit(bool);

impl AuditWriter for FixedAudit {
    fn append(&mut self, _record: &[u8]) -> io::Result<()> {
        if self.0 {
            Ok(())
        } else {
            Err(io::ErrorKind::StorageFull.into())
        }
    }
}

/// A sink only knows that it cannot write after it has tried to.
async fn audit(healthy: bool) -> JsonlAuditSink {
    let sink = JsonlAuditSink::with_writer(FixedAudit(healthy));
    let command = CommandIdentity::new("namespace", "run", "command");
    let start = AuditStart::new(&command, "GET", None, [], "policy-v1", "public");
    assert_eq!(sink.begin(start).await.is_ok(), healthy);
    sink
}

struct NoopResolver;

impl Resolver for NoopResolver {
    async fn resolve_all(&self, _host: &str) -> Result<Vec<IpAddr>, ResolveError> {
        Err(ResolveError::Failed)
    }
}

struct NoopConnector;

impl PinnedConnector for NoopConnector {
    async fn execute(
        &self,
        _request: ReviewedRequest,
        _target: ApprovedTarget,
        _body: BodyStream,
    ) -> Result<UpstreamResponse, ConnectError> {
        Err(ConnectError::Failed)
    }
}
