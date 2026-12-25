use super::{
    BrokerConfig, ConfigError, DedicatedResolver, PinnedConnector, PinnedHttpClient, Resolver,
    admission::PreAuthAdmission, session,
};
use crate::{
    audit::JsonlAuditSink,
    fetch_auth::{AuthError, ProbeAuthenticator, QuotaRegistry, TokenVerifier},
    fetch_policy::{HeaderPolicy, RedirectPolicy, TargetPolicy},
};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt as _},
    sync::Semaphore,
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroize;

#[cfg(target_os = "linux")]
const COUNTER_REPORT_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerCred {
    pub uid: u32,
    pub gid: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct BrokerMetricsSnapshot {
    pub active_pre_auth: u64,
    pub rejected_pre_auth: u64,
    pub handshake_timeouts: u64,
    pub body_frames_read: u64,
    pub resolver_calls: u64,
    pub connector_calls: u64,
}

#[derive(Default)]
pub(crate) struct BrokerMetrics {
    pub(crate) active_pre_auth: Arc<AtomicU64>,
    pub(crate) rejected_pre_auth: AtomicU64,
    pub(crate) handshake_timeouts: AtomicU64,
    pub(crate) body_frames_read: AtomicU64,
    pub(crate) resolver_calls: AtomicU64,
    pub(crate) connector_calls: AtomicU64,
}

impl BrokerMetrics {
    pub(crate) fn snapshot(&self) -> BrokerMetricsSnapshot {
        BrokerMetricsSnapshot {
            active_pre_auth: self.active_pre_auth.load(Ordering::Relaxed),
            rejected_pre_auth: self.rejected_pre_auth.load(Ordering::Relaxed),
            handshake_timeouts: self.handshake_timeouts.load(Ordering::Relaxed),
            body_frames_read: self.body_frames_read.load(Ordering::Relaxed),
            resolver_calls: self.resolver_calls.load(Ordering::Relaxed),
            connector_calls: self.connector_calls.load(Ordering::Relaxed),
        }
    }
}

pub(crate) struct BrokerKey {
    pub(crate) verifier: TokenVerifier,
    pub(crate) probe_authenticator: ProbeAuthenticator,
}

pub struct BrokerState<R, C> {
    pub(crate) config: BrokerConfig,
    pub(crate) resolver: R,
    pub(crate) connector: C,
    pub(crate) audit: JsonlAuditSink,
    /// The current key and perhaps the previous one.
    pub(crate) keys: Vec<BrokerKey>,
    pub(crate) quotas: QuotaRegistry,
    pub(crate) targets: TargetPolicy,
    pub(crate) headers: HeaderPolicy,
    pub(crate) redirects: RedirectPolicy,
    pub(crate) metrics: BrokerMetrics,
    pre_auth: Arc<Semaphore>,
    pub(crate) sessions: Semaphore,
    pub(crate) lower_limits_logged: AtomicBool,
    pub(crate) shutdown: CancellationToken,
}

impl<R, C> BrokerState<R, C> {
    pub fn new(
        config: BrokerConfig,
        signing_keys: &[&[u8]],
        resolver: R,
        connector: C,
        audit: JsonlAuditSink,
    ) -> Result<Self, BrokerError> {
        let policy = config.policy_config();
        let keys = signing_keys
            .iter()
            .map(|key| {
                Ok(BrokerKey {
                    verifier: TokenVerifier::new(key, config.auth_caps())?,
                    probe_authenticator: ProbeAuthenticator::new(key)?,
                })
            })
            .collect::<Result<_, AuthError>>()
            .map_err(|_| BrokerError::Configuration("broker signing key is invalid"))?;
        let pre_auth = Arc::new(Semaphore::new(config.pre_auth_connections));
        let sessions = Semaphore::new(config.max_sessions);
        Ok(Self {
            config,
            resolver,
            connector,
            audit,
            keys,
            quotas: QuotaRegistry::new(Duration::from_secs(60)),
            targets: TargetPolicy::new(policy.clone()),
            redirects: RedirectPolicy::new(&policy),
            headers: HeaderPolicy::new(policy),
            metrics: BrokerMetrics::default(),
            pre_auth,
            sessions,
            lower_limits_logged: AtomicBool::new(false),
            shutdown: CancellationToken::new(),
        })
    }

    pub(crate) fn admit_pre_auth(&self, accepted_at: Instant) -> Option<PreAuthAdmission> {
        PreAuthAdmission::try_acquire(
            &self.pre_auth,
            &self.metrics,
            accepted_at,
            self.config.handshake_timeout,
        )
    }
}

pub struct FetchBroker<R = DedicatedResolver, C = PinnedHttpClient> {
    state: Arc<BrokerState<R, C>>,
}

impl<R, C> FetchBroker<R, C> {
    pub fn with_components(
        config: BrokerConfig,
        signing_keys: &[&[u8]],
        resolver: R,
        connector: C,
        audit: JsonlAuditSink,
    ) -> Result<Self, BrokerError> {
        Ok(Self {
            state: Arc::new(BrokerState::new(
                config,
                signing_keys,
                resolver,
                connector,
                audit,
            )?),
        })
    }

    pub fn metrics(&self) -> BrokerMetricsSnapshot {
        self.state.metrics.snapshot()
    }

    pub fn state(&self) -> &Arc<BrokerState<R, C>> {
        &self.state
    }
}

impl<R, C> FetchBroker<R, C>
where
    R: Resolver + 'static,
    C: PinnedConnector + 'static,
{
    #[cfg(target_os = "linux")]
    pub async fn serve(&self) -> Result<(), BrokerError> {
        use tokio::{
            net::UnixListener,
            signal::unix::{SignalKind, signal},
            task::JoinSet,
        };

        // First, because a signal can come as soon as others see the socket.
        let mut terminate = signal(SignalKind::terminate()).map_err(BrokerError::Io)?;
        let mut interrupt = signal(SignalKind::interrupt()).map_err(BrokerError::Io)?;
        let socket_path = &self.state.config.socket_path;
        prepare_socket_path(socket_path)?;
        let listener = UnixListener::bind(socket_path)
            .map_err(|error| BrokerError::path("create the socket", socket_path, error))?;
        set_socket_permissions(socket_path, self.state.config.peer_gid)?;
        let _socket = OwnedSocket::capture(socket_path)?;
        let policies = self.state.config.policies.keys();
        let policies = policies.map(String::as_str).collect::<Vec<_>>();
        super::log::line(format_args!(
            "version {} listens on {}, policy version {}, policies: {}, limits: {}",
            env!("CARGO_PKG_VERSION"),
            socket_path.display(),
            self.state.config.policy_version,
            policies.join(" "),
            self.state.config.auth_caps().limits,
        ));
        if let Some(path) = &self.state.config.hmac_previous_key_file {
            super::log::line(format_args!(
                "also accepts the previous key in {}, remove AGENT_FETCH_HMAC_PREVIOUS_KEY_FILE \
                 when every runtime has the new key",
                path.display()
            ));
        }
        let mut connections = JoinSet::new();
        let mut counter_report = tokio::time::interval(COUNTER_REPORT_INTERVAL);
        let mut reported = BrokerMetricsSnapshot::default();
        loop {
            let stream = tokio::select! {
                _ = terminate.recv() => break,
                _ = interrupt.recv() => break,
                _ = counter_report.tick() => {
                    self.report_counters(&mut reported);
                    continue;
                }
                Some(_) = connections.join_next(), if !connections.is_empty() => continue,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        super::log::event("cannot accept a connection", error);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                },
            };
            let connection = stream.peer_cred().and_then(|peer| {
                let peer = PeerCred {
                    uid: peer.uid(),
                    gid: peer.gid(),
                };
                let closed = peer_closed(&stream)?;
                let state = Arc::clone(&self.state);
                Ok(serve_connection(stream, peer, state, closed))
            });
            connections.spawn(async move {
                let result = match connection {
                    Ok(connection) => connection.await,
                    Err(error) => Err(BrokerError::Io(error)),
                };
                if let Err(error) = result {
                    super::log::event("connection failed", error);
                }
            });
        }
        drop(listener);
        self.state.shutdown.cancel();
        if tokio::time::timeout(Duration::from_secs(5), async {
            while connections.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        }
        self.report_counters(&mut reported);
        Ok(())
    }

    /// The broker has no HTTP endpoint for metrics, so its counters go to the log when they have
    /// changed.
    #[cfg(target_os = "linux")]
    fn report_counters(&self, reported: &mut BrokerMetricsSnapshot) {
        let current = self.metrics();
        if current != *reported {
            let counters = serde_json::to_string(&current).expect("numbers are valid JSON");
            super::log::line(format_args!("counters {counters}"));
            *reported = current;
        }
    }
}

impl FetchBroker<DedicatedResolver, PinnedHttpClient> {
    pub async fn from_config(config: BrokerConfig) -> Result<Self, BrokerError> {
        let resolver = DedicatedResolver::new(&config.dns_servers, config.dns_timeout)
            .map_err(|_| BrokerError::Configuration("broker DNS initialization failed"))?;
        let mut keys = config.load_signing_keys().map_err(BrokerError::Config)?;
        let connector = PinnedHttpClient::new(config.connect_timeout, config.first_byte_timeout);
        let audit = JsonlAuditSink::open(
            &config.audit_path,
            config.audit_max_bytes,
            config.audit_max_files,
        )
        .map_err(|error| BrokerError::path("open the audit file", &config.audit_path, error))?;
        let key_refs = keys.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let broker = Self::with_components(config, &key_refs, resolver, connector, audit);
        keys.zeroize();
        broker
    }
}

/// Admits the connection before the returned future runs, so that connections get the free places
/// in their order. `closed` ends when the peer has closed the connection.
pub fn serve_connection<S, R, C>(
    mut stream: S,
    peer: PeerCred,
    state: Arc<BrokerState<R, C>>,
    closed: impl Future<Output = ()> + Send,
) -> impl Future<Output = Result<(), BrokerError>> + Send
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    R: Resolver + 'static,
    C: PinnedConnector + 'static,
{
    let admission = state.admit_pre_auth(Instant::now());
    async move {
        let Some(admission) = admission else {
            let _ = stream.shutdown().await;
            return Ok(());
        };
        session::run(stream, peer, state, admission, closed).await
    }
}

/// Ends when the peer has closed the connection, even if nobody has read yet what it has sent
/// before.
#[cfg(target_os = "linux")]
fn peer_closed(
    stream: &tokio::net::UnixStream,
) -> std::io::Result<impl Future<Output = ()> + Send + use<>> {
    use std::os::fd::AsFd as _;
    use tokio::io::{Interest, unix::AsyncFd};

    // The original is already registered for the session. The end of the connection is reported
    // for every interest, unread data is not reported for this one.
    let copy = stream.as_fd().try_clone_to_owned()?;
    // SAFETY: the owned descriptor stays open and unchanged as long as the `AsyncFd`.
    let copy = unsafe { AsyncFd::register_with_interest(copy, Interest::PRIORITY) }?;
    Ok(async move {
        let _ = copy.ready(Interest::PRIORITY).await;
    })
}

#[derive(Debug)]
pub enum BrokerError {
    Io(std::io::Error),
    Config(ConfigError),
    Configuration(&'static str),
    Path {
        action: &'static str,
        path: PathBuf,
        error: std::io::Error,
    },
}

impl BrokerError {
    fn path(action: &'static str, path: &Path, error: std::io::Error) -> Self {
        Self::Path {
            action,
            path: path.to_path_buf(),
            error,
        }
    }
}

impl fmt::Display for BrokerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "broker I/O failed: {error}"),
            Self::Config(error) => write!(formatter, "broker configuration failed: {error}"),
            Self::Configuration(message) => formatter.write_str(message),
            Self::Path {
                action,
                path,
                error,
            } => write!(formatter, "cannot {action} {}: {error}", path.display()),
        }
    }
}

impl std::error::Error for BrokerError {}

#[cfg(target_os = "linux")]
fn prepare_socket_path(path: &Path) -> Result<(), BrokerError> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(BrokerError::path("inspect the socket", path, error)),
    };
    if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
        return Err(BrokerError::Configuration(
            "refusing to remove a socket not owned by this broker",
        ));
    }
    std::fs::remove_file(path)
        .map_err(|error| BrokerError::path("remove the old socket", path, error))
}

#[cfg(target_os = "linux")]
fn set_socket_permissions(path: &Path, group: u32) -> Result<(), BrokerError> {
    use std::os::unix::fs::{PermissionsExt as _, chown};

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
        .and_then(|()| chown(path, None, Some(group)))
        .map_err(|error| BrokerError::path("give the runtime access to the socket", path, error))
}

#[cfg(target_os = "linux")]
struct OwnedSocket {
    path: std::path::PathBuf,
    device: u64,
    inode: u64,
}

#[cfg(target_os = "linux")]
impl OwnedSocket {
    fn capture(path: &Path) -> Result<Self, BrokerError> {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = std::fs::symlink_metadata(path).map_err(BrokerError::Io)?;
        Ok(Self {
            path: path.to_path_buf(),
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

#[cfg(target_os = "linux")]
impl Drop for OwnedSocket {
    fn drop(&mut self) {
        use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
        let Ok(metadata) = std::fs::symlink_metadata(&self.path) else {
            return;
        };
        if metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
            && metadata.uid() == unsafe { libc::geteuid() }
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}
