use super::super::{
    BrokerState, PinnedConnector, Resolver,
    transport::{BodyStream, ConnectError, ResolveError, ReviewedRequest, UpstreamResponse},
};
use super::{
    outcome::{AuditProgress, Failure},
    request::SessionRequest,
};
use crate::{
    fetch_policy::{ApprovedTarget, PolicyRules, ReviewedTarget, TargetHost, is_followed},
    fetch_protocol::{ClientFrame, FrameReader, ProtocolError},
};
use http::{Method, header};
use std::{net::IpAddr, sync::Arc};
use tokio::{io::AsyncRead, time::timeout};

pub(super) type AttemptResult = Result<UpstreamResponse, Failure>;

pub(super) struct FetchedResponse {
    pub(super) response: UpstreamResponse,
    /// A redirect may have changed the method of the request.
    pub(super) method: Method,
    pub(super) max_response: u64,
}

pub(super) async fn follow_redirects<R, C, Reader>(
    state: &BrokerState<R, C>,
    reader: &mut FrameReader<Reader>,
    request: &SessionRequest,
    response: UpstreamResponse,
    request_bytes: u64,
    audit_progress: &AuditProgress,
) -> Result<FetchedResponse, Failure>
where
    R: Resolver,
    C: PinnedConnector,
    Reader: AsyncRead + Unpin,
{
    let follow = request.follow;
    let max_response = request.max_response;
    let rules = Arc::clone(&request.rules);
    let mut request = request.request.clone();
    let mut response = response;
    let mut has_body = request_bytes > 0;
    let mut hops = 0_u8;
    loop {
        let location = response.headers.get(header::LOCATION);
        let Some(location) = location.filter(|_| follow && is_followed(response.status)) else {
            return Ok(FetchedResponse {
                response,
                method: request.method,
                max_response,
            });
        };
        let location = ascii_location(location.as_bytes());
        audit_progress.record_redirect(&request.target.url, &location);
        let decision = state.redirects.review(
            &request.target,
            response.status,
            &location,
            request.headers.clone(),
            request.method.clone(),
            has_body,
            hops,
        )?;
        hops += 1;
        has_body = false;
        request = ReviewedRequest {
            method: decision.method,
            target: decision.target,
            headers: decision.headers,
        };
        response = attempt_with_cancel(
            state,
            reader,
            &request,
            &rules,
            BodyStream::empty(),
            audit_progress,
        )
        .await?;
    }
}

pub(super) async fn attempt_with_cancel<R, C, Reader>(
    state: &BrokerState<R, C>,
    reader: &mut FrameReader<Reader>,
    request: &ReviewedRequest,
    rules: &PolicyRules,
    body: BodyStream,
    audit_progress: &AuditProgress,
) -> AttemptResult
where
    R: Resolver,
    C: PinnedConnector,
    Reader: AsyncRead + Unpin,
{
    tokio::select! {
        result = attempt(state, request, rules, body, audit_progress) => result,
        frame = reader.client_frame() => Err(cancel_frame(frame)),
    }
}

pub(super) async fn attempt<R, C>(
    state: &BrokerState<R, C>,
    request: &ReviewedRequest,
    rules: &PolicyRules,
    body: BodyStream,
    audit_progress: &AuditProgress,
) -> AttemptResult
where
    R: Resolver,
    C: PinnedConnector,
{
    let approved = approve(state, &request.target, rules, audit_progress).await?;
    let credentials = rules
        .credentials_for(&request.method, &request.target)
        .map_err(|name| {
            Failure::MissingCredential(format!(
                "the fetch policy of this command needs the credential {name} for this site, but \
                 the host program has not sent it in fetch_credentials"
            ))
        })?;
    let mut request = request.clone();
    for (name, value) in credentials {
        audit_progress.record_added_header(name);
        request.headers.insert(name.clone(), value.clone());
    }
    let response = state
        .connector
        .execute(request, approved, body)
        .await
        .map_err(connect_failure)?;
    audit_progress.record_status(response.status);
    Ok(response)
}

/// Resolves the name and checks everything that has to do with the target.
pub(super) async fn approve<R: Resolver, C>(
    state: &BrokerState<R, C>,
    target: &ReviewedTarget,
    rules: &PolicyRules,
    audit_progress: &AuditProgress,
) -> Result<ApprovedTarget, Failure> {
    audit_progress.record_target(&target.url);
    rules.check_host(target)?;
    let answers = match &target.host {
        TargetHost::Address(address) => vec![*address],
        TargetHost::Name(host) => resolve(state, host).await?,
    };
    let private = rules.private_target(&target.host, target.port);
    let networks = private.map_or(&[][..], |target| &target.networks);
    let mut approved = state
        .targets
        .review_answers(target.clone(), &answers, networks)?;
    approved.tls = private.and_then(|target| target.tls.clone());
    audit_progress.record_approved(&approved);
    state
        .metrics
        .connector_calls
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Ok(approved)
}

async fn resolve<R: Resolver, C>(
    state: &BrokerState<R, C>,
    host: &str,
) -> Result<Vec<IpAddr>, Failure> {
    state
        .metrics
        .resolver_calls
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let lookup = state.resolver.resolve_all(host);
    match timeout(state.config.dns_timeout, lookup).await {
        Ok(Ok(answers)) => Ok(answers),
        Ok(Err(ResolveError::Failed)) => Err(Failure::Network("the host name cannot be resolved")),
        Ok(Err(ResolveError::Timeout)) | Err(_) => {
            Err(Failure::Timeout("the host name was not resolved in time"))
        }
    }
}

pub(super) fn cancel_frame(frame: Result<ClientFrame, ProtocolError>) -> Failure {
    match frame {
        Ok(ClientFrame::Cancel) => {
            Failure::Canceled(crate::audit::AuditCancellationReason::ClientCancel)
        }
        Ok(_) => Failure::Protocol,
        Err(_) => Failure::Canceled(crate::audit::AuditCancellationReason::ClientDisconnect),
    }
}

pub(super) fn connect_failure(error: ConnectError) -> Failure {
    match error {
        ConnectError::Timeout => Failure::Timeout("the server did not answer in time"),
        ConnectError::Tls => Failure::Network("the TLS connection or the certificate was rejected"),
        ConnectError::Failed => Failure::Network("the connection failed"),
    }
}

/// Some servers send the path in UTF-8 or another encoding. The bytes stay the same this way.
fn ascii_location(raw: &[u8]) -> String {
    let mut location = String::with_capacity(raw.len());
    for &byte in raw {
        if byte.is_ascii() {
            location.push(char::from(byte));
        } else {
            location.push_str(&format!("%{byte:02X}"));
        }
    }
    location
}
