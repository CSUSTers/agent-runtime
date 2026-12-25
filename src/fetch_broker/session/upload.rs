use super::super::{
    BrokerState, PinnedConnector, Resolver,
    transport::{BodyDigest, BodySender, body_channel},
};
use super::{
    attempt::{AttemptResult, attempt, cancel_frame},
    outcome::{AuditProgress, Failure},
    request::{BODY_TOO_LARGE, SessionRequest},
};
use crate::fetch_protocol::{ClientFrame, FrameReader};
use std::sync::{Arc, Mutex, atomic::Ordering};
use tokio::io::AsyncRead;

const WRONG_LENGTH: &str = "request body does not have the declared length";

/// Sends the request while its body arrives. Returns the result and the length of the body.
pub(super) async fn stream_initial<R, C, Reader>(
    state: &BrokerState<R, C>,
    reader: &mut FrameReader<Reader>,
    request: &SessionRequest,
    digest: &Arc<Mutex<BodyDigest>>,
    audit_progress: &AuditProgress,
) -> Result<(AttemptResult, u64), Failure>
where
    R: Resolver,
    C: PinnedConnector,
    Reader: AsyncRead + Unpin,
{
    let (sender, body) = body_channel(request.declared_body_bytes, Arc::clone(digest));
    let attempt = attempt(
        state,
        &request.request,
        &request.rules,
        body,
        audit_progress,
    );
    tokio::pin!(attempt);
    let mut early = None;
    let bytes = {
        let upload = receive_body(state, reader, request, sender);
        tokio::pin!(upload);
        loop {
            tokio::select! {
                result = &mut attempt, if early.is_none() => match result {
                    Err(failure) if request.declared_body_bytes != Some(0) => return Err(failure),
                    result => early = Some(result),
                },
                bytes = &mut upload => break bytes?,
            }
        }
    };
    let result = match early {
        Some(result) => result,
        None => tokio::select! {
            result = &mut attempt => result,
            frame = reader.client_frame() => Err(cancel_frame(frame)),
        },
    };
    Ok((result, bytes))
}

async fn receive_body<R, C, Reader>(
    state: &BrokerState<R, C>,
    reader: &mut FrameReader<Reader>,
    request: &SessionRequest,
    sender: BodySender,
) -> Result<u64, Failure>
where
    Reader: AsyncRead + Unpin,
{
    let declared = request.declared_body_bytes;
    let mut bytes = 0;
    loop {
        match reader.client_frame().await {
            Ok(ClientFrame::BodyChunk(chunk)) => {
                state
                    .metrics
                    .body_frames_read
                    .fetch_add(1, Ordering::Relaxed);
                bytes += chunk.len() as u64;
                if bytes > request.max_body {
                    return Err(Failure::Policy(BODY_TOO_LARGE));
                }
                if declared.is_some_and(|declared| bytes > declared) {
                    return Err(Failure::Policy(WRONG_LENGTH));
                }
                // The server may have answered without waiting for the rest.
                let _ = sender.send(chunk).await;
            }
            Ok(ClientFrame::BodyEnd) if declared.is_none_or(|declared| bytes == declared) => {
                sender.finish();
                return Ok(bytes);
            }
            Ok(ClientFrame::BodyEnd) => return Err(Failure::Policy(WRONG_LENGTH)),
            frame => return Err(cancel_frame(frame)),
        }
    }
}
