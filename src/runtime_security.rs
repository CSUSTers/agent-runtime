use crate::exec::COMMAND_CONTROL_FD;
use crate::{
    config::FetchClaimLimits,
    fetch_auth::{
        EffectiveLimits, FetchClaims, POLICY_TOKEN_VERSION, PUBLIC_TOKEN_VERSION,
        ProbeAuthenticator, TokenIssuer,
    },
    fetch_policy::PUBLIC_POLICY,
    fetch_protocol::{
        BrokerFrame, ClientFrame, SecretString, read_broker_frame, write_client_frame,
    },
};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncRead, AsyncWrite};

pub const SHELL_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const TOKEN_GRACE: Duration = Duration::from_secs(10);
#[cfg(unix)]
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Debug)]
pub struct RuntimeFetchSecurity {
    socket_path: PathBuf,
    limits: FetchClaimLimits,
    issuer: Arc<TokenIssuer>,
    probe_authenticator: Arc<ProbeAuthenticator>,
}

#[derive(Debug)]
pub struct IssuedFetchCommand {
    pub claims: FetchClaims,
    pub token: SecretString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeSecurityError {
    InvalidSigningKey,
    Clock,
    Randomness,
    BrokerUnavailable(String),
}

impl RuntimeFetchSecurity {
    pub fn new(
        socket_path: impl AsRef<Path>,
        signing_key: impl AsRef<[u8]>,
        limits: FetchClaimLimits,
    ) -> Result<Self, RuntimeSecurityError> {
        let signing_key = signing_key.as_ref();
        let issuer =
            TokenIssuer::new(signing_key).map_err(|_| RuntimeSecurityError::InvalidSigningKey)?;
        let probe_authenticator = ProbeAuthenticator::new(signing_key)
            .map_err(|_| RuntimeSecurityError::InvalidSigningKey)?;
        Ok(Self {
            socket_path: socket_path.as_ref().to_path_buf(),
            limits,
            issuer: Arc::new(issuer),
            probe_authenticator: Arc::new(probe_authenticator),
        })
    }

    pub fn issue_for_command(
        &self,
        namespace: &str,
        run_id: &str,
        command_id: String,
        policy: &str,
        effective_timeout: Duration,
        now: SystemTime,
    ) -> Result<IssuedFetchCommand, RuntimeSecurityError> {
        let issued_at_unix = i64::try_from(
            now.duration_since(UNIX_EPOCH)
                .map_err(|_| RuntimeSecurityError::Clock)?
                .as_secs(),
        )
        .map_err(|_| RuntimeSecurityError::Clock)?;
        let lifetime = effective_timeout.saturating_add(TOKEN_GRACE).as_secs();
        let expires_at_unix = issued_at_unix.saturating_add_unsigned(lifetime);
        let (protocol_version, policy) = if policy == PUBLIC_POLICY {
            (PUBLIC_TOKEN_VERSION, None)
        } else {
            (POLICY_TOKEN_VERSION, Some(policy.to_string()))
        };
        let claims = FetchClaims {
            protocol_version,
            policy,
            policy_version: self.limits.policy_version.clone(),
            namespace: namespace.to_string(),
            run_id: run_id.to_string(),
            command_id,
            issued_at_unix,
            expires_at_unix,
            max_concurrency: self.limits.max_concurrency,
            max_requests: self.limits.max_requests,
            max_request_bytes: self.limits.max_request_bytes,
            max_response_bytes: self.limits.max_response_bytes,
        };
        let token = self.issuer.issue(&claims);
        Ok(IssuedFetchCommand { claims, token })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn policy_version(&self) -> &str {
        &self.limits.policy_version
    }

    pub(crate) fn max_request_bytes(&self) -> u64 {
        self.limits.max_request_bytes
    }

    /// Names the limits of the broker that are lower than those of the runtime. The lower ones
    /// apply, so this is no error.
    pub async fn probe_stream<S>(&self, stream: &mut S) -> Result<String, RuntimeSecurityError>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| RuntimeSecurityError::Randomness)?;
        let probe = self.probe_authenticator.create_probe(
            self.limits.protocol_version,
            &self.limits.policy_version,
            nonce,
        );
        write_client_frame(stream, &ClientFrame::Probe(probe))
            .await
            .map_err(unavailable)?;
        let ready = match read_broker_frame(stream).await.map_err(unavailable)? {
            BrokerFrame::Ready(ready) => ready,
            BrokerFrame::Error(error) => return Err(unavailable(error.message)),
            _ => return Err(unavailable("the answer to the probe is no answer")),
        };
        if ready.protocol_version != self.limits.protocol_version
            || ready.policy_version != self.limits.policy_version
            || ready.nonce != nonce
            || self.probe_authenticator.verify_ready(&ready).is_err()
        {
            return Err(unavailable(
                "the answer to the probe is not signed correctly",
            ));
        }
        let limits = EffectiveLimits {
            max_concurrency: self.limits.max_concurrency,
            max_requests: self.limits.max_requests,
            max_request_bytes: self.limits.max_request_bytes,
            max_response_bytes: self.limits.max_response_bytes,
        };
        Ok(ready
            .limits
            .map(|broker| broker.lower_than(&limits))
            .unwrap_or_default())
    }

    pub async fn probe(&self) -> Result<String, RuntimeSecurityError> {
        #[cfg(unix)]
        {
            tokio::time::timeout(PROBE_TIMEOUT, async {
                let mut stream = tokio::net::UnixStream::connect(&self.socket_path)
                    .await
                    .map_err(|error| {
                        unavailable(format_args!(
                            "cannot connect to {}: {error}",
                            self.socket_path.display()
                        ))
                    })?;
                self.probe_stream(&mut stream).await
            })
            .await
            .unwrap_or_else(|_| Err(unavailable("the broker did not answer in time")))
        }
        #[cfg(not(unix))]
        {
            Err(unavailable("fetch requires Unix sockets"))
        }
    }
}

fn unavailable(reason: impl fmt::Display) -> RuntimeSecurityError {
    RuntimeSecurityError::BrokerUnavailable(reason.to_string())
}

impl fmt::Display for RuntimeSecurityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidSigningKey => "runtime fetch signing key is invalid",
            Self::Clock => "runtime clock cannot issue fetch credentials",
            Self::Randomness => "runtime could not create a command identity",
            Self::BrokerUnavailable(reason) => reason,
        })
    }
}

impl std::error::Error for RuntimeSecurityError {}

pub(crate) fn default_shell_environment() -> Vec<(String, String)> {
    vec![
        ("PATH".to_string(), SHELL_PATH.to_string()),
        ("HOME".to_string(), "/tmp".to_string()),
        (
            "AGENT_FETCH_CONTROL_FD".to_string(),
            COMMAND_CONTROL_FD.to_string(),
        ),
    ]
}

pub(crate) fn random_command_id() -> Result<String, RuntimeSecurityError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| RuntimeSecurityError::Randomness)?;
    Ok(crate::hex_string(&bytes))
}
