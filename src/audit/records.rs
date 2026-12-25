use crate::{fetch_auth::CommandIdentity, hex_string};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use url::Url;

/// What is known before the broker contacts anybody. Both records of a request have it.
#[derive(Clone, Debug, Serialize)]
pub struct AuditStart {
    namespace_sha256: String,
    run_id_sha256: String,
    command_id_sha256: String,
    method: String,
    /// `None` if the URL of the request cannot be parsed.
    normalized_origin: Option<AuditOrigin>,
    query_byte_len: u64,
    query_sha256: String,
    sensitive_headers: Vec<AuditSensitiveHeader>,
    policy_version: String,
    policy: String,
}

impl AuditStart {
    pub fn new(
        command: &CommandIdentity,
        method: impl Into<String>,
        url: Option<&Url>,
        sensitive_headers: impl IntoIterator<Item = AuditSensitiveHeader>,
        policy_version: impl Into<String>,
        policy: impl Into<String>,
    ) -> Self {
        let query = url.and_then(Url::query).unwrap_or_default();
        Self {
            namespace_sha256: sha256_hex(command.namespace.as_bytes()),
            run_id_sha256: sha256_hex(command.run_id.as_bytes()),
            command_id_sha256: sha256_hex(command.command_id.as_bytes()),
            method: method.into(),
            normalized_origin: url.map(AuditOrigin::from),
            query_byte_len: query.len() as u64,
            query_sha256: sha256_hex(query.as_bytes()),
            sensitive_headers: sensitive_headers.into_iter().collect(),
            policy_version: policy_version.into(),
            policy: policy.into(),
        }
    }
}

/// Proves that the first record of a request was written.
#[derive(Clone, Debug)]
pub struct AuditTransaction(pub(super) AuditStart);

/// Scheme, host and port of a URL. The other parts may contain secrets, so they are never written.
#[derive(Clone, Debug, Serialize)]
pub struct AuditOrigin(String);

impl From<&Url> for AuditOrigin {
    fn from(url: &Url) -> Self {
        Self(url.origin().ascii_serialization())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AuditSensitiveHeader {
    name: String,
    byte_len: u64,
    sha256: String,
}

impl AuditSensitiveHeader {
    pub fn new(name: &str, value: &[u8]) -> Self {
        Self {
            name: name.to_ascii_lowercase(),
            byte_len: value.len() as u64,
            sha256: sha256_hex(value),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AuditCompletion {
    /// Of the last response, which may be a redirect.
    pub status: Option<u16>,
    /// The host of the last request, or of the redirect that was rejected.
    pub final_origin: Option<AuditOrigin>,
    /// The first of the addresses that passed the check for `final_origin`.
    pub approved_ip: Option<IpAddr>,
    /// The address of `final_origin` that accepted the TCP connection.
    pub connected_ip: Option<IpAddr>,
    /// The hosts before `final_origin`.
    pub redirect_chain: Vec<AuditRedirect>,
    /// Names of the headers with credentials that the broker has added.
    pub added_headers: Vec<String>,
    pub network_bytes: u64,
    pub decoded_bytes: u64,
    #[serde(flatten)]
    pub request_body: AuditBodyDigest,
    pub duration_ms: u64,
    pub quota: AuditQuotaUse,
    pub rejection_reason: Option<AuditRejectionReason>,
    pub rejection_detail: Option<String>,
    pub cancellation_reason: Option<AuditCancellationReason>,
}

/// What the upstream connection has taken of the request body.
#[derive(Clone, Debug, Serialize)]
pub struct AuditBodyDigest {
    pub request_body_bytes: u64,
    pub request_body_sha256: String,
}

impl Default for AuditBodyDigest {
    fn default() -> Self {
        Self {
            request_body_bytes: 0,
            request_body_sha256: sha256_hex(b""),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AuditRedirect {
    pub normalized_origin: AuditOrigin,
    pub approved_ip: Option<IpAddr>,
    pub connected_ip: Option<IpAddr>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct AuditQuotaUse {
    pub requests_used: u64,
    pub concurrent_requests: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditRejectionReason {
    Authentication,
    Policy,
    Protocol,
    Quota,
    Timeout,
    AuditUnavailable,
    Upstream,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditCancellationReason {
    BrokerShutdown,
    BrokenPipe,
    ClientCancel,
    ClientDisconnect,
    Timeout,
}

#[derive(Serialize)]
pub(super) struct TimedAuditRecord<'a> {
    pub(super) unix_time_ms: u64,
    #[serde(flatten)]
    pub(super) record: AuditRecord<'a>,
}

#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(super) enum AuditRecord<'a> {
    Start(&'a AuditStart),
    Completion {
        #[serde(flatten)]
        start: &'a AuditStart,
        #[serde(flatten)]
        completion: &'a AuditCompletion,
    },
    /// Records are missing between `since_unix_ms` and the time of this record.
    Outage {
        since_unix_ms: u64,
        lost_records: u64,
    },
}

fn sha256_hex(value: &[u8]) -> String {
    hex_string(&Sha256::digest(value))
}
