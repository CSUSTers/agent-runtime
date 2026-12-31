mod attempt;
mod handshake;
mod outcome;
mod request;
mod response;
mod tunnel;
mod upload;

use super::{
    BrokerError, BrokerState, PeerCred, PinnedConnector, Resolver, admission::PreAuthAdmission,
    stream::FrameWriter, transport::BodyDigest,
};
use crate::{
    audit::AuditCancellationReason,
    fetch_protocol::{
        BrokerFrame, ClientFrame, FETCH_PROTOCOL_VERSION, FetchProtocolErrorFrame,
        FetchResponseEnd, FrameReader, ProtocolError,
    },
};
use outcome::{
    AuditProgress, CompletedRequest, DEADLINE, Failure, completion, protocol_failure, protocol_io,
};
use request::{audit_start, request_timeout, review_request};
use std::{
    sync::{Arc, Mutex, PoisonError, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{Instant, timeout, timeout_at},
};

const ERROR_FRAME_TIMEOUT: Duration = Duration::from_secs(1);

pub(crate) async fn run<S, R, C>(
    stream: S,
    peer: PeerCred,
    state: Arc<BrokerState<R, C>>,
    admission: PreAuthAdmission,
    closed: impl Future<Output = ()> + Send,
) -> Result<(), BrokerError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
    R: Resolver + 'static,
    C: PinnedConnector + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let mut reader = FrameReader::new(reader);
    let mut writer = FrameWriter::new(writer);
    let pre_auth = tokio::select! {
        _ = state.shutdown.cancelled() => return Ok(()),
        result = tokio::time::timeout_at(
            admission.deadline(),
            handshake::authenticate(&mut reader, &mut writer, peer, &state),
        ) => result,
    };
    let authenticated = match pre_auth {
        Ok(result) => result?,
        Err(_) => {
            state
                .metrics
                .handshake_timeouts
                .fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
    };
    let Some((claims, credentials)) = authenticated else {
        return Ok(());
    };
    // Held until the end, also while the last frame waits for the client.
    let session = state.sessions.try_acquire();
    let head = match tokio::select! {
        _ = state.shutdown.cancelled() => return Ok(()),
        result = tokio::time::timeout_at(admission.deadline(), reader.client_frame()) => result,
    } {
        Ok(Ok(ClientFrame::Request(head))) => head,
        Ok(_) => return reject(&mut writer, Failure::Protocol).await,
        Err(_) => {
            state
                .metrics
                .handshake_timeouts
                .fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
    };
    drop(admission);
    let transaction = match state.audit.begin(audit_start(&claims, &head, &state)).await {
        Ok(transaction) => transaction,
        Err(_) => return reject(&mut writer, Failure::Audit).await,
    };
    let started = Instant::now();
    let mut deadline = started + state.config.total_timeout;
    let mut lease = None;
    let audit_progress = AuditProgress::new();
    let digest = Arc::new(Mutex::new(BodyDigest::default()));
    let admitted = match &session {
        Ok(_) => review_request(&state, &claims, &credentials, head).and_then(|request| {
            lease = Some(state.quotas.acquire(&claims).map_err(quota_failure)?);
            Ok(request)
        }),
        Err(_) => Err(quota_failure(format_args!(
            "the broker already has {} requests at the same time, try again later",
            state.config.max_sessions
        ))),
    };
    let result = match admitted {
        Ok(request) => {
            let (allowed, timed_out) = request_timeout(&state, &request);
            deadline = started + allowed;
            let request = run_request(
                &state,
                &mut reader,
                &mut writer,
                &request,
                &digest,
                &audit_progress,
            );
            // Dropping the request also ends its connection to the server.
            tokio::select! {
                biased;
                () = state.shutdown.cancelled() => {
                    Err(Failure::Canceled(AuditCancellationReason::BrokerShutdown))
                }
                result = timeout_at(deadline, request) => result.unwrap_or(Err(timed_out)),
                // While the request waits for the server, it does not read from the client.
                () = closed => {
                    Err(Failure::Canceled(AuditCancellationReason::ClientDisconnect))
                }
            }
        }
        Err(failure) => Err(failure),
    };
    let request_body = digest
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .snapshot();
    let completion = completion(
        &result,
        started.elapsed(),
        lease.as_ref(),
        &audit_progress,
        request_body,
    );
    // The client may send its next request as soon as this one has failed.
    drop(lease);
    let completion_result = state.audit.complete(transaction, completion).await;
    match (result, completion_result) {
        (Ok(done), Ok(())) => {
            let end = BrokerFrame::ResponseEnd(FetchResponseEnd {
                protocol_version: FETCH_PROTOCOL_VERSION,
                body_bytes: done.decoded_bytes,
            });
            match timeout_at(deadline, writer.send(&end)).await {
                // The peer can leave while the completed request is being audited.
                Ok(Err(ProtocolError::Io(error)))
                    if outcome::response_pipe_closed(error.kind()) =>
                {
                    Ok(())
                }
                Ok(sent) => sent.map_err(protocol_io),
                Err(_) => reject(&mut writer, Failure::Timeout(DEADLINE)).await,
            }
        }
        (Ok(_), Err(_)) => reject(&mut writer, Failure::Audit).await,
        (Err(Failure::Canceled(_)), _) => Ok(()),
        (Err(failure), _) => reject(&mut writer, failure).await,
    }
}

fn quota_failure(reason: impl std::fmt::Display) -> Failure {
    super::log::event("quota rejected a request", &reason);
    Failure::Quota(reason.to_string())
}

async fn run_request<R, C, Reader, Writer>(
    state: &BrokerState<R, C>,
    reader: &mut FrameReader<Reader>,
    writer: &mut FrameWriter<Writer>,
    request: &request::SessionRequest,
    digest: &Arc<Mutex<BodyDigest>>,
    audit_progress: &AuditProgress,
) -> Result<CompletedRequest, Failure>
where
    R: Resolver,
    C: PinnedConnector,
    Reader: AsyncRead + Unpin,
    Writer: AsyncWrite + Unpin,
{
    writer
        .send(&BrokerFrame::Continue)
        .await
        .map_err(protocol_failure)?;
    if request.request.method == http::Method::CONNECT {
        return tunnel::run(state, reader, writer, request, digest, audit_progress).await;
    }
    let (response, uploaded) =
        upload::stream_initial(state, reader, request, digest, audit_progress).await?;
    let response = match response {
        Err(Failure::Network(_))
            if uploaded == 0 && is_idempotent_method(&request.request.method) =>
        {
            attempt::attempt_with_cancel(
                state,
                reader,
                &request.request,
                &request.rules,
                super::transport::BodyStream::empty(),
                audit_progress,
            )
            .await?
        }
        response => response?,
    };
    let response =
        attempt::follow_redirects(state, reader, request, response, uploaded, audit_progress)
            .await?;
    response::forward_response(
        state,
        reader,
        writer,
        response,
        &request.rules,
        audit_progress,
    )
    .await
}

fn is_idempotent_method(method: &http::Method) -> bool {
    matches!(
        method,
        &http::Method::GET
            | &http::Method::HEAD
            | &http::Method::OPTIONS
            | &http::Method::PUT
            | &http::Method::DELETE
    )
}

async fn reject<W: AsyncWrite + Unpin>(
    writer: &mut FrameWriter<W>,
    failure: Failure,
) -> Result<(), BrokerError> {
    if writer.interrupted() {
        return Ok(());
    }
    let error = BrokerFrame::Error(FetchProtocolErrorFrame {
        protocol_version: FETCH_PROTOCOL_VERSION,
        code: failure.code(),
        message: failure.message(),
    });
    // The peer has often gone already, for example because its own time is over too.
    let _ = timeout(ERROR_FRAME_TIMEOUT, writer.send(&error)).await;
    Ok(())
}
