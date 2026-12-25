use super::{
    COMMAND_CONTROL_CANCEL_GRACE, CommandControlPacket, RuntimeFetchProxyError,
    binding::CommandContext, control::ReceivedControlPacket, socket::LocalStream,
};
use crate::{
    fetch_limits::{DEFAULT_TIMEOUT, MAX_TIMEOUT},
    fetch_protocol::{
        AuthMetadata, BrokerFrame, ClientFrame, ClientHello, ErrorCode, FETCH_PROTOCOL_VERSION,
        FetchProtocolErrorFrame, FrameReader, FrameWriter, LocalClientFrame, LocalRuntimeFrame,
        ProtocolError, write_client_frame,
    },
    runtime_security::IssuedFetchCommand,
};
use std::{sync::Arc, time::Duration};
use tokio::{
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::SemaphorePermit,
    time::timeout,
};

mod tunnel;

pub(super) async fn serve_local_session(
    packet: ReceivedControlPacket,
    context: &Arc<CommandContext>,
) {
    let Ok(local) = LocalStream::new(packet.stream) else {
        return;
    };
    let mut local_reader = FrameReader::new(&local);
    let mut writer = FrameWriter::new(&local);
    let request_timeout = packet
        .metadata
        .request
        .timeout_ms
        .map_or(DEFAULT_TIMEOUT, Duration::from_millis)
        .min(MAX_TIMEOUT);
    let session = async {
        let result = async {
            let _permit = wait_for_turn(&mut local_reader, context).await?;
            run_session(&mut local_reader, &mut writer, packet.metadata, context).await
        }
        .await;
        if let Err(error) = result
            && !writer.interrupted()
        {
            let _ = writer.send_local(&LocalRuntimeFrame::from(error)).await;
        }
    };
    if timeout(request_timeout, session).await.is_err() && !writer.interrupted() {
        let error = RuntimeFetchProxyError::timeout("fetch timed out");
        answer(&mut writer, error).await;
    }
}

/// Answers a request that finds too many others waiting before it.
pub(super) async fn refuse_local_session(packet: ReceivedControlPacket) {
    let Ok(local) = LocalStream::new(packet.stream) else {
        return;
    };
    let error = RuntimeFetchProxyError::network(
        "too many fetch requests of this command are waiting, run fewer at a time",
    );
    answer(&mut FrameWriter::new(&local), error).await;
}

/// The client has little time to take an answer that comes after the end of its own time.
async fn answer(writer: &mut FrameWriter<&LocalStream>, error: RuntimeFetchProxyError) {
    let frame = LocalRuntimeFrame::from(SessionError::from(error));
    let _ = timeout(COMMAND_CONTROL_CANCEL_GRACE, writer.send_local(&frame)).await;
}

/// What a peer has sent before it closed the connection is already there.
const PENDING_ERROR_TIMEOUT: Duration = Duration::from_millis(100);

/// The fetch command sends nothing before `Continue`. If it is readable while the request waits,
/// it has given up, and the broker must not see the request any more.
async fn wait_for_turn<'a>(
    local_reader: &mut FrameReader<&LocalStream>,
    context: &'a CommandContext,
) -> Result<SemaphorePermit<'a>, RuntimeFetchProxyError> {
    tokio::select! {
        biased;
        early = local_reader.local_client_frame() => match early {
            Ok(LocalClientFrame::Cancel) | Err(_) => {
                Err(RuntimeFetchProxyError::network("local session was canceled"))
            }
            Ok(_) => Err(super::state_error("local body arrived before Broker Continue")),
        },
        permit = context.session_permits.acquire() => {
            Ok(permit.expect("the semaphore is never closed"))
        }
    }
}

async fn run_session(
    local_reader: &mut FrameReader<&LocalStream>,
    writer: &mut FrameWriter<&LocalStream>,
    metadata: CommandControlPacket,
    context: &Arc<CommandContext>,
) -> Result<(), SessionError> {
    let Some(socket_path) = &context.broker_socket else {
        return Err(
            RuntimeFetchProxyError::with_code(ErrorCode::Auth, super::FETCH_DISABLED).into(),
        );
    };
    let issued = context.issued.as_ref().ok_or_else(|| {
        RuntimeFetchProxyError::with_code(
            ErrorCode::Auth,
            "the fetch policy of this command is none, so it has no access to the network",
        )
    })?;
    if is_tunnel(&metadata) && !context.tunnels {
        return Err(RuntimeFetchProxyError::with_code(
            ErrorCode::Auth,
            "tunnels are only available in the namespace sandbox",
        )
        .into());
    }
    let broker = UnixStream::connect(socket_path)
        .await
        .map_err(|_| RuntimeFetchProxyError::network("the fetch broker is not reachable"))?;
    proxy_session(local_reader, writer, broker, metadata, issued, context).await
}

async fn proxy_session(
    local_reader: &mut FrameReader<&LocalStream>,
    writer: &mut FrameWriter<&LocalStream>,
    broker: UnixStream,
    metadata: CommandControlPacket,
    issued: &IssuedFetchCommand,
    context: &Arc<CommandContext>,
) -> Result<(), SessionError> {
    let (broker_reader, broker_writer) = broker.into_split();
    let mut broker = BrokerLink {
        frames: FrameReader::new(broker_reader),
        writer: broker_writer,
    };
    let hello = ClientFrame::Hello(ClientHello {
        protocol_version: FETCH_PROTOCOL_VERSION,
    });
    broker.send(&hello).await?;
    if !matches!(broker.receive().await?, BrokerFrame::Hello(_)) {
        return Err(super::state_error("broker Hello is missing or out of order").into());
    }
    let auth = ClientFrame::Auth(AuthMetadata {
        protocol_version: FETCH_PROTOCOL_VERSION,
        token: issued.token.clone(),
        credentials: context.credentials.clone(),
    });
    broker.send(&auth).await?;
    if broker.receive().await? != BrokerFrame::Authenticated {
        return Err(super::state_error("broker authentication is missing or out of order").into());
    }
    let check_status = metadata.request.check_status;
    let is_tunnel = is_tunnel(&metadata);
    broker.send(&ClientFrame::Request(metadata.request)).await?;

    let continue_frame = tokio::select! {
        biased;
        early = local_reader.local_client_frame() => {
            let _ = early;
            let _ = write_client_frame(&mut broker.writer, &ClientFrame::Cancel).await;
            return Err(super::state_error("local body arrived before Broker Continue").into());
        }
        frame = broker.receive() => frame?,
    };
    if continue_frame != BrokerFrame::Continue {
        return Err(super::state_error("broker Continue is missing or out of order").into());
    }
    writer.send_local(&LocalRuntimeFrame::Continue).await?;
    if is_tunnel {
        return tunnel::relay(local_reader, writer, broker).await;
    }
    loop {
        let frame = tokio::select! {
            biased;
            early = broker.receive() => return Err(ended_early(early)),
            frame = local_reader.local_client_frame() => frame?,
        };
        match frame {
            LocalClientFrame::BodyChunk(bytes) => {
                broker.send(&ClientFrame::BodyChunk(bytes)).await?;
            }
            LocalClientFrame::BodyEnd => {
                broker.send(&ClientFrame::BodyEnd).await?;
                break;
            }
            LocalClientFrame::Cancel => {
                let _ = write_client_frame(&mut broker.writer, &ClientFrame::Cancel).await;
                return Err(RuntimeFetchProxyError::network("local session was canceled").into());
            }
        }
    }
    super::response::relay_response(
        local_reader,
        writer,
        broker.frames,
        broker.writer,
        metadata.output_path,
        check_status,
        context,
    )
    .await
}

fn is_tunnel(metadata: &CommandControlPacket) -> bool {
    metadata.request.method == "CONNECT"
}

/// Why a session ended without a response.
pub(super) enum SessionError {
    /// The broker has given the reason, and the command gets it as it is.
    Broker(FetchProtocolErrorFrame),
    Proxy(RuntimeFetchProxyError),
}

impl From<RuntimeFetchProxyError> for SessionError {
    fn from(error: RuntimeFetchProxyError) -> Self {
        Self::Proxy(error)
    }
}

impl From<ProtocolError> for SessionError {
    fn from(error: ProtocolError) -> Self {
        Self::Proxy(RuntimeFetchProxyError::protocol(error.to_string()))
    }
}

impl From<SessionError> for LocalRuntimeFrame {
    fn from(error: SessionError) -> Self {
        Self::Error(match error {
            SessionError::Broker(error) => error,
            SessionError::Proxy(error) => FetchProtocolErrorFrame {
                protocol_version: FETCH_PROTOCOL_VERSION,
                code: error.code(),
                message: match error.code() {
                    ErrorCode::Policy => format!("fetch output rejected: {error}"),
                    ErrorCode::Protocol => format!("fetch protocol failed: {error}"),
                    ErrorCode::Internal => format!("fetch output failed: {error}"),
                    _ => error.to_string(),
                },
            },
        })
    }
}

/// The connection to the broker until the request is sent.
struct BrokerLink {
    frames: FrameReader<OwnedReadHalf>,
    writer: OwnedWriteHalf,
}

impl BrokerLink {
    async fn receive(&mut self) -> Result<BrokerFrame, SessionError> {
        match self.frames.broker_frame().await? {
            BrokerFrame::Error(error) => Err(SessionError::Broker(error)),
            frame => Ok(frame),
        }
    }

    /// The broker does not read the rest of a request that it has rejected. Its reason is more
    /// useful than the write error that follows.
    async fn send(&mut self, frame: &ClientFrame) -> Result<(), SessionError> {
        let sent = tokio::select! {
            biased;
            early = self.frames.broker_frame() => {
                return Err(match early {
                    Ok(BrokerFrame::Error(error)) => SessionError::Broker(error),
                    early => ended_early(early.map_err(SessionError::from)),
                });
            }
            sent = write_client_frame(&mut self.writer, frame) => sent,
        };
        let Err(error) = sent else {
            return Ok(());
        };
        match timeout(PENDING_ERROR_TIMEOUT, self.receive()).await {
            Ok(Err(SessionError::Broker(error))) => Err(SessionError::Broker(error)),
            _ => Err(error.into()),
        }
    }
}

fn ended_early(early: Result<BrokerFrame, SessionError>) -> SessionError {
    match early {
        Ok(_) => super::state_error("broker answered before the end of the request").into(),
        Err(error) => error,
    }
}
