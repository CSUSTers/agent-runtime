//! Sessions of a broker with a scripted upstream, over connections in memory.

// Not every test program needs all of it.
#![allow(dead_code)]

use agent_runtime::{
    audit::JsonlAuditSink,
    fetch_auth::{FetchClaims, TokenIssuer},
    fetch_broker::{
        BodyStream, BrokerConfig, ConfigError, ConnectError, FetchBroker, PeerCred,
        PinnedConnector, PinnedHttpClient, ResolveError, Resolver, ReviewedRequest,
        UpstreamResponse, UpstreamStream, serve_connection,
    },
    fetch_policy::ApprovedTarget,
    fetch_protocol::{
        AuthMetadata, BrokerFrame, ClientFrame, ClientHello, ErrorCode, FETCH_PROTOCOL_VERSION,
        FetchCredentials, FetchRequestHead, FetchResponseHead, SecretString, read_broker_frame,
        write_client_frame,
    },
};
use bytes::Bytes;
use futures_util::StreamExt as _;
use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use serde_json::Value;
use std::{
    collections::VecDeque,
    future::pending,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, DuplexStream},
    task::JoinHandle,
};

const KEY: &[u8] = b"a sufficiently long broker test signing key";
const PEER: PeerCred = PeerCred { uid: 101, gid: 102 };

pub fn config(overrides: &[(&str, &str)]) -> BrokerConfig {
    try_config(overrides).unwrap()
}

pub fn try_config(overrides: &[(&str, &str)]) -> Result<BrokerConfig, ConfigError> {
    let defaults = [
        ("AGENT_FETCH_ENABLED", "true"),
        ("AGENT_FETCH_SOCKET", "/unused.sock"),
        ("AGENT_FETCH_PEER_UID", "101"),
        ("AGENT_FETCH_PEER_GID", "102"),
        ("AGENT_FETCH_HMAC_KEY_FILE", "/unused.key"),
        ("AGENT_FETCH_DENY_CIDRS", "192.0.2.0/24"),
        ("AGENT_FETCH_DNS_SERVERS", "192.0.2.53:53"),
        ("AGENT_FETCH_AUDIT_PATH", "/unused.jsonl"),
        ("AGENT_FETCH_POLICY_VERSION", "policy-v1"),
    ];
    BrokerConfig::from_env(|name| {
        overrides
            .iter()
            .chain(&defaults)
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string())
    })
}

pub struct Broker {
    pub broker: FetchBroker<PublicResolver, Upstream>,
    config: BrokerConfig,
    token: SecretString,
    credentials: FetchCredentials,
    pub requests: Arc<Mutex<Vec<ReviewedRequest>>>,
    pub uploaded_bytes: Arc<AtomicUsize>,
    pub audit: Arc<Mutex<Vec<Value>>>,
    audit_delay_ms: Arc<AtomicU64>,
    answer_at_once: Arc<AtomicBool>,
    local_server: Arc<Mutex<Option<SocketAddr>>>,
}

impl Broker {
    /// The upstream answers one request after the other with `responses`.
    pub fn new(
        config: BrokerConfig,
        responses: impl IntoIterator<Item = UpstreamResponse>,
    ) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let uploaded_bytes = Arc::new(AtomicUsize::new(0));
        let answer_at_once = Arc::new(AtomicBool::new(false));
        let local_server = Arc::new(Mutex::new(None));
        let upstream = Upstream {
            local_server: Arc::clone(&local_server),
            answer_at_once: Arc::clone(&answer_at_once),
            uploaded_bytes: Arc::clone(&uploaded_bytes),
            responses: Mutex::new(responses.into_iter().collect()),
            requests: Arc::clone(&requests),
        };
        let token = token(&config, None);
        let audit = Arc::new(Mutex::new(Vec::new()));
        let audit_delay_ms = Arc::new(AtomicU64::new(0));
        let sink = JsonlAuditSink::with_writer(RecordedAudit {
            records: Arc::clone(&audit),
            delay_ms: Arc::clone(&audit_delay_ms),
        });
        let broker =
            FetchBroker::with_components(config.clone(), &[KEY], PublicResolver, upstream, sink)
                .unwrap();
        Self {
            broker,
            config,
            token,
            credentials: FetchCredentials::new(),
            requests,
            uploaded_bytes,
            audit,
            audit_delay_ms,
            answer_at_once,
            local_server,
        }
    }

    /// Commands get this policy instead of `public`.
    pub fn with_policy(mut self, policy: &str) -> Self {
        self.token = token(&self.config, Some(policy));
        self
    }

    /// The requests that start the commands contain these values.
    pub fn with_credentials(mut self, credentials: FetchCredentials) -> Self {
        self.credentials = credentials;
        self
    }

    /// Every audit record takes this time.
    pub fn with_slow_audit(self, delay_ms: u64) -> Self {
        self.audit_delay_ms.store(delay_ms, Ordering::Relaxed);
        self
    }

    /// The upstream answers at once.
    pub fn without_reading_the_body(self) -> Self {
        self.answer_at_once.store(true, Ordering::Relaxed);
        self
    }

    /// The real client talks to this server, whatever address it was told.
    pub fn with_local_server(self, address: SocketAddr) -> Self {
        *self.local_server.lock().unwrap() = Some(address);
        self
    }

    /// Serves a connection that somebody else opened.
    #[cfg(unix)]
    pub fn serve(&self, stream: tokio::net::UnixStream) -> JoinHandle<()> {
        let state = Arc::clone(self.broker.state());
        tokio::spawn(async move {
            serve_connection(stream, PEER, state, pending())
                .await
                .unwrap();
        })
    }

    /// Returns after the request head was sent. The broker answers with `Continue` or an error.
    pub async fn send(
        &self,
        request: FetchRequestHead,
        buffer_bytes: usize,
    ) -> (DuplexStream, JoinHandle<()>) {
        let (mut client, server) = tokio::io::duplex(buffer_bytes);
        let state = Arc::clone(self.broker.state());
        let session = tokio::spawn(async move {
            serve_connection(server, PEER, state, pending())
                .await
                .unwrap();
        });
        self.send_over(&mut client, request).await;
        (client, session)
    }

    /// The same over a connection that is already open.
    pub async fn send_over<S>(&self, client: &mut S, request: FetchRequestHead)
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let hello = ClientFrame::Hello(ClientHello {
            protocol_version: FETCH_PROTOCOL_VERSION,
        });
        write_client_frame(client, &hello).await.unwrap();
        assert!(matches!(
            read_broker_frame(client).await.unwrap(),
            BrokerFrame::Hello(_)
        ));
        let auth = ClientFrame::Auth(AuthMetadata {
            protocol_version: FETCH_PROTOCOL_VERSION,
            token: self.token.clone(),
            credentials: self.credentials.clone(),
        });
        write_client_frame(client, &auth).await.unwrap();
        assert!(matches!(
            read_broker_frame(client).await.unwrap(),
            BrokerFrame::Authenticated
        ));
        write_client_frame(client, &ClientFrame::Request(request))
            .await
            .unwrap();
    }

    /// Runs a request without a body to its end.
    pub async fn fetch(
        &self,
        request: FetchRequestHead,
    ) -> Result<(FetchResponseHead, Vec<u8>), ErrorCode> {
        let (mut client, session) = self.send(request, 1024 * 1024).await;
        let mut head = None;
        let mut body = Vec::new();
        let result = loop {
            match read_broker_frame(&mut client).await.unwrap() {
                BrokerFrame::Continue => {
                    write_client_frame(&mut client, &ClientFrame::BodyEnd)
                        .await
                        .unwrap();
                }
                BrokerFrame::ResponseHead(received) => head = Some(received),
                BrokerFrame::ResponseChunk(chunk) => body.extend_from_slice(&chunk),
                BrokerFrame::ResponseEnd(end) => {
                    assert_eq!(end.body_bytes, body.len() as u64);
                    break Ok((head.expect("the head comes before the end"), body));
                }
                BrokerFrame::Error(error) => break Err(error.code),
                frame => panic!("unexpected frame: {frame:?}"),
            }
        };
        session.await.unwrap();
        result
    }
}

pub fn request(method: &str, url: &str) -> FetchRequestHead {
    FetchRequestHead {
        protocol_version: FETCH_PROTOCOL_VERSION,
        method: method.to_string(),
        url: url.to_string(),
        headers: Vec::new(),
        follow: true,
        check_status: false,
        timeout_ms: None,
        declared_body_bytes: Some(0),
    }
}

pub fn response(status: u16, headers: &[(&str, &[u8])], body: &[u8]) -> UpstreamResponse {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_bytes(value).unwrap(),
        );
    }
    let chunks = body
        .chunks(16 * 1024)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect::<Vec<_>>();
    UpstreamResponse::from_chunks(StatusCode::from_u16(status).unwrap(), map, chunks)
}

fn token(config: &BrokerConfig, policy: Option<&str>) -> SecretString {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    TokenIssuer::new(KEY).unwrap().issue(&FetchClaims {
        protocol_version: if policy.is_some() { 2 } else { 1 },
        policy: policy.map(ToString::to_string),
        policy_version: config.policy_version.clone(),
        namespace: "namespace".to_string(),
        run_id: "run".to_string(),
        command_id: "command".to_string(),
        issued_at_unix: now,
        expires_at_unix: now + 60,
        max_concurrency: config.max_concurrency,
        max_requests: config.max_requests,
        max_request_bytes: config.request_body_max_bytes,
        max_response_bytes: config.response_decoded_max_bytes,
    })
}

pub struct PublicResolver;

impl Resolver for PublicResolver {
    async fn resolve_all(&self, host: &str) -> Result<Vec<IpAddr>, ResolveError> {
        Ok(match host.strip_suffix(".private.example") {
            // `10-1-2-3.private.example`, several addresses are separated by dots.
            Some(addresses) => addresses
                .split('.')
                .map(|address| address.replace('-', ".").parse().unwrap())
                .collect(),
            None => vec![IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))],
        })
    }
}

pub struct Upstream {
    responses: Mutex<VecDeque<UpstreamResponse>>,
    requests: Arc<Mutex<Vec<ReviewedRequest>>>,
    uploaded_bytes: Arc<AtomicUsize>,
    answer_at_once: Arc<AtomicBool>,
    local_server: Arc<Mutex<Option<SocketAddr>>>,
}

impl PinnedConnector for Upstream {
    async fn connect(&self, mut target: ApprovedTarget) -> Result<UpstreamStream, ConnectError> {
        let local_server = *self.local_server.lock().unwrap();
        target.addresses = vec![local_server.ok_or(ConnectError::Failed)?];
        let timeout = Duration::from_secs(10);
        let client = PinnedHttpClient::new(timeout, timeout);
        client.connect(target).await
    }

    async fn execute(
        &self,
        request: ReviewedRequest,
        mut target: ApprovedTarget,
        mut body: BodyStream,
    ) -> Result<UpstreamResponse, ConnectError> {
        self.requests.lock().unwrap().push(request.clone());
        let local_server = *self.local_server.lock().unwrap();
        if let Some(address) = local_server {
            target.addresses = vec![address];
            let timeout = Duration::from_secs(10);
            let client = PinnedHttpClient::new(timeout, timeout);
            return client.execute(request, target, body).await;
        }
        target.record_connection(target.addresses.last().unwrap().ip());
        while !self.answer_at_once.load(Ordering::Relaxed)
            && let Some(chunk) = body.next().await
        {
            self.uploaded_bytes
                .fetch_add(chunk?.len(), Ordering::Relaxed);
        }
        let response = self.responses.lock().unwrap().pop_front();
        response.ok_or(ConnectError::Failed)
    }
}

struct RecordedAudit {
    records: Arc<Mutex<Vec<Value>>>,
    delay_ms: Arc<AtomicU64>,
}

impl agent_runtime::audit::AuditWriter for RecordedAudit {
    fn append(&mut self, serialized_record: &[u8]) -> std::io::Result<()> {
        std::thread::sleep(Duration::from_millis(self.delay_ms.load(Ordering::Relaxed)));
        let record = serde_json::from_slice(serialized_record)?;
        self.records.lock().unwrap().push(record);
        Ok(())
    }
}
