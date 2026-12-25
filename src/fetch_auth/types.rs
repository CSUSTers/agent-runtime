use serde::{Deserialize, Serialize};
use std::{
    fmt,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchClaims {
    /// Of the token only. The connection has its own.
    pub protocol_version: u16,
    /// Missing for `public`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    pub policy_version: String,
    pub namespace: String,
    pub run_id: String,
    pub command_id: String,
    pub issued_at_unix: i64,
    pub expires_at_unix: i64,
    pub max_concurrency: u16,
    pub max_requests: u16,
    pub max_request_bytes: u64,
    pub max_response_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CommandIdentity {
    pub namespace: String,
    pub run_id: String,
    pub command_id: String,
}

impl CommandIdentity {
    pub fn new(
        namespace: impl Into<String>,
        run_id: impl Into<String>,
        command_id: impl Into<String>,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            run_id: run_id.into(),
            command_id: command_id.into(),
        }
    }

    pub(super) fn from_claims(claims: &FetchClaims) -> Self {
        Self::new(
            claims.namespace.clone(),
            claims.run_id.clone(),
            claims.command_id.clone(),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrokerAuthCaps {
    pub policy_version: String,
    pub limits: EffectiveLimits,
    pub max_future_iat: Duration,
}

/// The limits of one side, or the lower ones of both.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveLimits {
    pub max_concurrency: u16,
    pub max_requests: u16,
    pub max_request_bytes: u64,
    pub max_response_bytes: u64,
}

impl From<&FetchClaims> for EffectiveLimits {
    fn from(claims: &FetchClaims) -> Self {
        Self {
            max_concurrency: claims.max_concurrency,
            max_requests: claims.max_requests,
            max_request_bytes: claims.max_request_bytes,
            max_response_bytes: claims.max_response_bytes,
        }
    }
}

impl EffectiveLimits {
    /// By the names of the broker configuration.
    fn named(&self) -> [(&'static str, u64); 4] {
        [
            ("AGENT_FETCH_MAX_CONCURRENCY", self.max_concurrency.into()),
            ("AGENT_FETCH_MAX_REQUESTS", self.max_requests.into()),
            ("AGENT_FETCH_REQUEST_BODY_MAX_BYTES", self.max_request_bytes),
            (
                "AGENT_FETCH_RESPONSE_DECODED_MAX_BYTES",
                self.max_response_bytes,
            ),
        ]
    }

    pub(super) fn min(&self, other: &Self) -> Self {
        Self {
            max_concurrency: self.max_concurrency.min(other.max_concurrency),
            max_requests: self.max_requests.min(other.max_requests),
            max_request_bytes: self.max_request_bytes.min(other.max_request_bytes),
            max_response_bytes: self.max_response_bytes.min(other.max_response_bytes),
        }
    }

    /// Names the limits of the broker that are lower than those of the runtime. Empty if none is.
    pub fn lower_than(&self, runtime: &Self) -> String {
        self.named()
            .into_iter()
            .zip(runtime.named())
            .filter(|((_, broker), (_, runtime))| broker < runtime)
            .map(|((name, broker), (_, runtime))| {
                format!("{name} is {broker}, the runtime has {runtime}")
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

impl fmt::Display for EffectiveLimits {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let limits = self.named().map(|(name, value)| format!("{name}={value}"));
        formatter.write_str(&limits.join(" "))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedClaims {
    pub claims: FetchClaims,
    pub policy: String,
    pub effective_limits: EffectiveLimits,
    pub identity: CommandIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthErrorKind {
    InvalidSigningKey,
    MalformedToken,
    InvalidSignature,
    ClockBeforeUnixEpoch,
    Expired,
    IssuedInFuture,
    ProtocolVersionMismatch,
    PolicyVersionMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthError {
    kind: AuthErrorKind,
}

impl AuthError {
    pub(crate) fn new(kind: AuthErrorKind) -> Self {
        Self { kind }
    }

    pub fn kind(&self) -> AuthErrorKind {
        self.kind
    }
}

impl AuthError {
    pub fn message(&self) -> &'static str {
        match self.kind {
            AuthErrorKind::InvalidSigningKey => "fetch token signing key is invalid",
            AuthErrorKind::MalformedToken => "fetch token is malformed",
            AuthErrorKind::InvalidSignature => {
                "the signature is invalid, the runtime and the broker probably use different keys"
            }
            AuthErrorKind::ClockBeforeUnixEpoch => "system clock is before the Unix epoch",
            AuthErrorKind::Expired => "fetch token has expired",
            AuthErrorKind::IssuedInFuture => "fetch token was issued too far in the future",
            AuthErrorKind::ProtocolVersionMismatch => "fetch token protocol version does not match",
            AuthErrorKind::PolicyVersionMismatch => {
                "the runtime and the broker have different policy versions"
            }
        }
    }
}

impl fmt::Display for AuthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for AuthError {}

pub(crate) fn unix_seconds(time: SystemTime) -> Result<i64, AuthError> {
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_err(|_| AuthError::new(AuthErrorKind::ClockBeforeUnixEpoch))?
        .as_secs();
    i64::try_from(seconds).map_err(|_| AuthError::new(AuthErrorKind::ClockBeforeUnixEpoch))
}

pub(super) fn duration_seconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}
