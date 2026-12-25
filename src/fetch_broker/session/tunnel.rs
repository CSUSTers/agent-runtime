use super::super::{
    BrokerState, PinnedConnector, Resolver, stream::FrameWriter, transport::BodyDigest,
};
use super::{
    attempt::{approve, cancel_frame, connect_failure},
    outcome::{AuditProgress, CompletedRequest, Failure, protocol_failure},
    request::SessionRequest,
};
use crate::fetch_protocol::{
    BrokerFrame, ClientFrame, FETCH_PROTOCOL_VERSION, FetchResponseHead, FrameReader,
    MAX_BODY_FRAME_BYTES,
};
use bytes::Bytes;
use http::StatusCode;
use std::sync::{Mutex, PoisonError};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    sync::Notify,
    time::timeout,
};

const TOO_LARGE: &str = "the tunnel has reached its byte limit";
const INTERRUPTED: &str = "the connection of the tunnel was interrupted";

/// Connects to the server and forwards bytes in both directions until the server closes the
/// connection.
pub(super) async fn run<R, C, Reader, Writer>(
    state: &BrokerState<R, C>,
    reader: &mut FrameReader<Reader>,
    writer: &mut FrameWriter<Writer>,
    request: &SessionRequest,
    digest: &Mutex<BodyDigest>,
    audit_progress: &AuditProgress,
) -> Result<CompletedRequest, Failure>
where
    R: Resolver,
    C: PinnedConnector,
    Reader: AsyncRead + Unpin,
    Writer: AsyncWrite + Unpin,
{
    let connect = async {
        let target = &request.request.target;
        let approved = approve(state, target, &request.rules, audit_progress).await?;
        let connected = state.connector.connect(approved).await;
        connected.map_err(connect_failure)
    };
    let server = tokio::select! {
        frame = reader.client_frame() => return Err(cancel_frame(frame)),
        server = connect => server?,
    };
    audit_progress.record_status(StatusCode::OK);
    let head = BrokerFrame::ResponseHead(FetchResponseHead {
        protocol_version: FETCH_PROTOCOL_VERSION,
        status: 200,
        reason: "Connection established".to_string(),
        headers: Vec::new(),
    });
    writer.send(&head).await.map_err(protocol_failure)?;

    let (mut from_server, mut to_server) = tokio::io::split(server);
    let activity = Notify::new();
    let upload = async {
        let mut sent = 0;
        let mut ended = false;
        loop {
            match reader.client_frame().await {
                Ok(ClientFrame::BodyChunk(chunk)) if !ended => {
                    sent += chunk.len() as u64;
                    if sent > request.max_body {
                        return Failure::Policy(TOO_LARGE);
                    }
                    if to_server.write_all(&chunk).await.is_err() {
                        // What the server has sent before is still on its way.
                        std::future::pending::<()>().await;
                    }
                    digest
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .add(&chunk);
                    activity.notify_one();
                }
                Ok(ClientFrame::BodyEnd) if !ended => {
                    let _ = to_server.shutdown().await;
                    ended = true;
                }
                frame => return cancel_frame(frame),
            }
        }
    };
    let max_response = request
        .max_response
        .min(state.config.response_network_max_bytes);
    let progress = audit_progress.response_progress();
    let download = async {
        let mut received = 0;
        let mut buffer = vec![0; MAX_BODY_FRAME_BYTES];
        loop {
            let length = from_server
                .read(&mut buffer)
                .await
                .map_err(|_| Failure::Network(INTERRUPTED))?;
            if length == 0 {
                return Ok(CompletedRequest {
                    decoded_bytes: received,
                });
            }
            received += length as u64;
            progress.record_network(length as u64);
            if received > max_response {
                return Err(Failure::Policy(TOO_LARGE));
            }
            let chunk = Bytes::copy_from_slice(&buffer[..length]);
            writer
                .send(&BrokerFrame::ResponseChunk(chunk))
                .await
                .map_err(protocol_failure)?;
            progress.record_decoded(length as u64);
            activity.notify_one();
        }
    };
    let idle = async {
        let limit = state.config.tunnel_idle_timeout;
        while timeout(limit, activity.notified()).await.is_ok() {}
    };
    tokio::select! {
        failure = upload => Err(failure),
        result = download => result,
        _ = idle => Err(Failure::Timeout("nothing was sent through the tunnel for too long")),
    }
}
