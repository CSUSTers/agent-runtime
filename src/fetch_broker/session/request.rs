use super::super::BrokerState;
use crate::{
    audit::{AuditSensitiveHeader, AuditStart},
    fetch_auth::VerifiedClaims,
    fetch_broker::transport::ReviewedRequest,
    fetch_policy::PolicyRules,
    fetch_protocol::{FetchCredentials, FetchRequestHead},
};
use http::Method;
use std::{sync::Arc, time::Duration};
use url::Url;

use super::outcome::{DEADLINE, Failure};

const UNKNOWN_POLICY: &str = "the fetch policy of this command is not defined in the broker";
pub(super) const BODY_TOO_LARGE: &str = "request body exceeds the byte limit";

pub(super) fn review_request<R, C>(
    state: &BrokerState<R, C>,
    claims: &VerifiedClaims,
    credentials: &FetchCredentials,
    head: FetchRequestHead,
) -> Result<SessionRequest, Failure> {
    let method = Method::from_bytes(head.method.as_bytes())
        .map_err(|_| Failure::Policy("the request method is invalid"))?;
    let rules = state
        .config
        .policies
        .get(&claims.policy)
        .ok_or(Failure::Policy(UNKNOWN_POLICY))?;
    let target = state.targets.normalize(&head.url)?;
    if method == Method::CONNECT {
        rules.check_tunnel(&target)?;
    }
    let headers = state.headers.review(&head.headers)?;
    let max_body = claims.effective_limits.max_request_bytes;
    if head
        .declared_body_bytes
        .is_some_and(|bytes| bytes > max_body)
    {
        return Err(Failure::Policy(BODY_TOO_LARGE));
    }
    Ok(SessionRequest {
        request: ReviewedRequest {
            method,
            target,
            headers,
        },
        rules: Arc::new(rules.with_credentials(credentials)),
        follow: head.follow,
        declared_body_bytes: head.declared_body_bytes,
        timeout_ms: head.timeout_ms,
        max_body,
        max_response: claims.effective_limits.max_response_bytes,
    })
}

/// Also describes requests that are rejected afterwards, so it uses the request as it is.
pub(super) fn audit_start<R, C>(
    claims: &VerifiedClaims,
    head: &FetchRequestHead,
    state: &BrokerState<R, C>,
) -> AuditStart {
    let method = Method::from_bytes(head.method.as_bytes());
    let url = Url::parse(&head.url);
    let sensitive = head
        .headers
        .iter()
        .filter(|(name, _)| state.headers.is_sensitive(name))
        .map(|(name, value)| AuditSensitiveHeader::new(name, value.as_bytes()));
    AuditStart::new(
        &claims.identity,
        method.as_ref().map_or("invalid-method", Method::as_str),
        url.as_ref().ok(),
        sensitive,
        &state.config.policy_version,
        &claims.policy,
    )
}

/// The time for the request and the failure at its end.
pub(super) fn request_timeout<R, C>(
    state: &BrokerState<R, C>,
    request: &SessionRequest,
) -> (Duration, Failure) {
    let limit = state.config.total_timeout;
    match request.timeout_ms.map(Duration::from_millis) {
        Some(timeout) if timeout > limit => (
            limit,
            Failure::Timeout("the broker does not allow more time for a request"),
        ),
        timeout => (timeout.unwrap_or(limit), Failure::Timeout(DEADLINE)),
    }
}

#[derive(Clone)]
pub(super) struct SessionRequest {
    pub(super) request: ReviewedRequest,
    pub(super) rules: Arc<PolicyRules>,
    pub(super) follow: bool,
    pub(super) declared_body_bytes: Option<u64>,
    pub(super) timeout_ms: Option<u64>,
    pub(super) max_body: u64,
    pub(super) max_response: u64,
}
