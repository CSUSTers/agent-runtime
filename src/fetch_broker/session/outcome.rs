use super::super::{
    BrokerError,
    stream::{ResponseProgress, StreamError},
};
use crate::{
    audit::{
        AuditBodyDigest, AuditCancellationReason, AuditCompletion, AuditOrigin, AuditQuotaUse,
        AuditRedirect, AuditRejectionReason,
    },
    fetch_auth::QuotaLease,
    fetch_policy::{ApprovedTarget, PolicyError},
    fetch_protocol::{ErrorCode, ProtocolError},
};
use http::{HeaderName, StatusCode};
use std::{
    net::IpAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use url::Url;

pub(super) struct AuditProgress {
    context: Mutex<AuditContext>,
    response_progress: Arc<ResponseProgress>,
}

#[derive(Default)]
struct AuditContext {
    /// Only what is known before the end of the request.
    completion: AuditCompletion,
    connected: Arc<Mutex<Option<IpAddr>>>,
}

impl AuditContext {
    fn connected_ip(&self) -> Option<IpAddr> {
        *self
            .connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl AuditProgress {
    pub(super) fn new() -> Self {
        Self {
            context: Mutex::default(),
            response_progress: Arc::new(ResponseProgress::default()),
        }
    }

    fn context(&self) -> MutexGuard<'_, AuditContext> {
        self.context.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn record_target(&self, url: &Url) {
        self.context().completion.final_origin = Some(url.into());
    }

    pub(super) fn record_approved(&self, target: &ApprovedTarget) {
        let mut context = self.context();
        context.completion.approved_ip = Some(target.addresses[0].ip());
        context.connected = Arc::clone(&target.connected);
    }

    pub(super) fn record_added_header(&self, name: &HeaderName) {
        let added = &mut self.context().completion.added_headers;
        if !added.iter().any(|known| name == known.as_str()) {
            added.push(name.to_string());
        }
    }

    pub(super) fn record_status(&self, status: StatusCode) {
        self.context().completion.status = Some(status.as_u16());
    }

    /// Comes before the review of the redirect, which may reject it.
    pub(super) fn record_redirect(&self, from: &Url, location: &str) {
        let mut context = self.context();
        let connected_ip = context.connected_ip();
        let completion = &mut context.completion;
        completion.redirect_chain.push(AuditRedirect {
            normalized_origin: from.into(),
            approved_ip: completion.approved_ip.take(),
            connected_ip,
        });
        completion.final_origin = from.join(location).ok().as_ref().map(AuditOrigin::from);
        context.connected = Arc::default();
    }

    pub(super) fn response_progress(&self) -> Arc<ResponseProgress> {
        Arc::clone(&self.response_progress)
    }
}

pub(super) struct CompletedRequest {
    pub(super) decoded_bytes: u64,
}

pub(super) fn completion(
    result: &Result<CompletedRequest, Failure>,
    duration: Duration,
    lease: Option<&QuotaLease>,
    audit_progress: &AuditProgress,
    request_body: AuditBodyDigest,
) -> AuditCompletion {
    let mut context = audit_progress.context();
    let (network_bytes, decoded_bytes) = audit_progress.response_progress.snapshot();
    let failure = result.as_ref().err();
    AuditCompletion {
        connected_ip: context.connected_ip(),
        network_bytes,
        decoded_bytes,
        duration_ms: duration.as_millis() as u64,
        quota: AuditQuotaUse {
            requests_used: lease.map_or(0, |lease| lease.requests_used().into()),
            concurrent_requests: lease.map_or(0, |lease| lease.concurrent_requests().into()),
        },
        request_body,
        rejection_reason: failure.and_then(Failure::rejection_reason),
        rejection_detail: failure.and_then(Failure::detail),
        cancellation_reason: failure.and_then(Failure::cancellation_reason),
        ..std::mem::take(&mut context.completion)
    }
}

pub(super) fn protocol_io(error: ProtocolError) -> BrokerError {
    match error {
        ProtocolError::Io(error) => BrokerError::Io(error),
        _ => BrokerError::Configuration("broker protocol encoding failed"),
    }
}

pub(super) fn protocol_failure(error: ProtocolError) -> Failure {
    match error {
        ProtocolError::Io(error) if response_pipe_closed(error.kind()) => {
            Failure::Canceled(AuditCancellationReason::BrokenPipe)
        }
        ProtocolError::MetadataTooLarge { .. } => {
            Failure::Policy("response headers exceed the byte limit")
        }
        _ => Failure::Network("the response could not be sent to the runtime"),
    }
}

pub(super) fn response_pipe_closed(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::UnexpectedEof
    )
}

pub(super) fn stream_failure(error: StreamError) -> Failure {
    match error {
        StreamError::Policy(message) => Failure::Policy(message),
        StreamError::Upstream => Failure::Network("the response was interrupted or is invalid"),
        StreamError::Output(error) => protocol_failure(error),
    }
}

/// The whole request has run out of time.
pub(super) const DEADLINE: &str = "";

/// The texts go to the command. They name the reason, but no address that the broker resolved.
pub(super) enum Failure {
    Auth(&'static str),
    Quota(String),
    Audit,
    Policy(&'static str),
    /// Like `Policy`, with a text that names the credential.
    MissingCredential(String),
    Timeout(&'static str),
    Network(&'static str),
    Protocol,
    Canceled(AuditCancellationReason),
}

impl Failure {
    pub(super) fn code(&self) -> ErrorCode {
        match self {
            Self::Auth(_) | Self::Audit => ErrorCode::Auth,
            Self::Quota(_) => ErrorCode::Quota,
            Self::Policy(_) | Self::MissingCredential(_) => ErrorCode::Policy,
            Self::Timeout(_) => ErrorCode::Timeout,
            Self::Network(_) | Self::Canceled(_) => ErrorCode::Network,
            Self::Protocol => ErrorCode::Protocol,
        }
    }

    pub(super) fn message(&self) -> String {
        match self {
            Self::Auth(reason) => format!("broker authentication rejected the request: {reason}"),
            Self::Quota(reason) => format!("broker quota rejected the request: {reason}"),
            Self::Audit => "broker cannot write its audit log".to_string(),
            Self::Policy(reason) => format!("broker policy rejected the request: {reason}"),
            Self::MissingCredential(reason) => {
                format!("broker policy rejected the request: {reason}")
            }
            Self::Timeout(DEADLINE) => "fetch timed out".to_string(),
            Self::Timeout(reason) => format!("fetch timed out: {reason}"),
            Self::Network(reason) => format!("broker upstream request failed: {reason}"),
            Self::Protocol => "broker protocol rejected the request".to_string(),
            Self::Canceled(_) => "broker request was canceled".to_string(),
        }
    }

    fn detail(&self) -> Option<String> {
        match self {
            Self::Timeout(DEADLINE) | Self::Audit | Self::Protocol | Self::Canceled(_) => None,
            Self::Auth(reason)
            | Self::Policy(reason)
            | Self::Timeout(reason)
            | Self::Network(reason) => Some(reason.to_string()),
            Self::Quota(reason) | Self::MissingCredential(reason) => Some(reason.clone()),
        }
    }

    fn rejection_reason(&self) -> Option<AuditRejectionReason> {
        match self {
            Self::Auth(_) => Some(AuditRejectionReason::Authentication),
            Self::Quota(_) => Some(AuditRejectionReason::Quota),
            Self::Audit => Some(AuditRejectionReason::AuditUnavailable),
            Self::Policy(_) | Self::MissingCredential(_) => Some(AuditRejectionReason::Policy),
            Self::Timeout(_) => Some(AuditRejectionReason::Timeout),
            Self::Network(_) => Some(AuditRejectionReason::Upstream),
            Self::Protocol => Some(AuditRejectionReason::Protocol),
            Self::Canceled(_) => None,
        }
    }

    fn cancellation_reason(&self) -> Option<AuditCancellationReason> {
        match self {
            Self::Canceled(reason) => Some(reason.clone()),
            Self::Timeout(_) => Some(AuditCancellationReason::Timeout),
            _ => None,
        }
    }
}

impl From<PolicyError> for Failure {
    fn from(error: PolicyError) -> Self {
        Self::Policy(error.message())
    }
}
