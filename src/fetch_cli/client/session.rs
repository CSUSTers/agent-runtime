use super::NO_MORE_REQUESTS;
use crate::{
    fetch_cli::{
        FetchCli, FetchError, FetchErrorKind, body::PreparedBody,
        workspace_io::normalize_output_path,
    },
    fetch_protocol::{
        ErrorCode, FETCH_PROTOCOL_VERSION, FetchProtocolErrorFrame, FetchRequestHead, FrameReader,
        LocalRuntimeFrame, ProtocolError,
    },
    runtime_fetch_proxy::CommandControlPacket,
};
use std::{io, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt as _},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    time::timeout,
};

/// What the runtime has sent before it closed the session is already there.
const PENDING_ERROR_TIMEOUT: Duration = Duration::from_millis(100);

pub(super) fn control_packet(
    cli: &FetchCli,
    declared_body_bytes: Option<u64>,
) -> Result<CommandControlPacket, FetchError> {
    let request = FetchRequestHead {
        protocol_version: FETCH_PROTOCOL_VERSION,
        method: cli.method.as_str().to_string(),
        url: cli.url.clone(),
        headers: cli
            .headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
        follow: cli.follow,
        check_status: cli.check_status,
        timeout_ms: cli.timeout.map(|duration| duration.as_millis() as u64),
        declared_body_bytes,
    };
    let output_path = cli
        .output
        .as_deref()
        .map(normalize_output_path)
        .transpose()?;
    Ok(CommandControlPacket {
        protocol_version: FETCH_PROTOCOL_VERSION,
        request,
        output_path,
    })
}

pub(super) async fn execute<I, O, E>(
    cli: &FetchCli,
    body: PreparedBody,
    stdin: &mut I,
    stdout: &mut O,
    stderr: &mut E,
    reader: &mut OwnedReadHalf,
    writer: &mut OwnedWriteHalf,
) -> Result<(), FetchError>
where
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    let mut reader = FrameReader::new(reader);
    match reader
        .local_runtime_frame()
        .await
        .map_err(closed_without_reply)?
    {
        LocalRuntimeFrame::Continue => {}
        LocalRuntimeFrame::Error(error) => return Err(server_error(error)),
        _ => return Err(network("runtime did not accept request metadata")),
    }
    tokio::select! {
        biased;
        early = reader.local_runtime_frame() => {
            return Err(match early.map_err(protocol)? {
                LocalRuntimeFrame::Error(error) => server_error(error),
                _ => network("runtime answered before the end of the request"),
            });
        }
        sent = body.send(stdin, writer) => if let Err(error) = sent {
            // If the runtime has given up, its reason is more useful than the failed write.
            if error.kind() == FetchErrorKind::NetworkProtocol
                && let Ok(Ok(LocalRuntimeFrame::Error(reason))) =
                    timeout(PENDING_ERROR_TIMEOUT, reader.local_runtime_frame()).await
            {
                return Err(server_error(reason));
            }
            return Err(error);
        },
    }

    let head = match reader.local_runtime_frame().await.map_err(protocol)? {
        LocalRuntimeFrame::ResponseHead(head) => head,
        LocalRuntimeFrame::Error(error) => return Err(server_error(error)),
        _ => return Err(network("runtime did not send the response head")),
    };
    if cli.show_headers {
        let mut text = format!("HTTP {} {}\n", head.status, head.reason);
        for (name, value) in &head.headers {
            text += &format!("{name}: {value}\n");
        }
        text += "\n";
        inform(stderr, &text).await;
    }

    let runtime_output = cli.output.is_some();
    let expected_output_commit = runtime_output && !(cli.check_status && head.status >= 400);
    let body_bytes =
        receive_body(&mut reader, stdout, runtime_output, expected_output_commit).await?;
    if cli.output.is_none() {
        stdout.flush().await.map_err(output_io)?;
    }
    if body_bytes > 0
        && let Some(encoding) = remaining_encoding(&head.headers)
    {
        let note = format!("fetch: note: the body is still encoded ({encoding})\n");
        inform(stderr, &note).await;
    }
    if cli.check_status && head.status >= 400 {
        return Err(FetchError::new(
            FetchErrorKind::Status,
            format!("HTTP status {} {}", head.status, head.reason),
        ));
    }
    Ok(())
}

/// The result does not depend on whether somebody reads this.
pub(super) async fn inform(stderr: &mut (impl AsyncWrite + Unpin), text: &str) {
    let _ = stderr.write_all(text.as_bytes()).await;
    let _ = stderr.flush().await;
}

/// The broker removes `Content-Encoding` from the head when it decodes the body.
fn remaining_encoding(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .filter(|(name, _)| name == "content-encoding")
        .map(|(_, value)| value.as_str())
        .find(|value| {
            value
                .split(',')
                .any(|part| !matches!(part.trim().to_ascii_lowercase().as_str(), "" | "identity"))
        })
}

async fn receive_body<O: AsyncWrite + Unpin>(
    reader: &mut FrameReader<&mut OwnedReadHalf>,
    stdout: &mut O,
    runtime_output: bool,
    expected_output_commit: bool,
) -> Result<u64, FetchError> {
    let mut received = 0_u64;
    loop {
        match reader.local_runtime_frame().await.map_err(protocol)? {
            LocalRuntimeFrame::ResponseChunk(chunk) => {
                if runtime_output {
                    return Err(network(
                        "runtime sent response body bytes for a committed output",
                    ));
                }
                received = received
                    .checked_add(chunk.len() as u64)
                    .ok_or_else(|| network("response length overflow"))?;
                stdout.write_all(&chunk).await.map_err(output_io)?;
            }
            LocalRuntimeFrame::ResponseEnd(end) => {
                if end.output_committed != expected_output_commit {
                    return Err(network(
                        "runtime output commit result does not match request metadata",
                    ));
                }
                if !runtime_output && end.body_bytes != received {
                    return Err(network(
                        "runtime response length does not match streamed body",
                    ));
                }
                return Ok(end.body_bytes);
            }
            LocalRuntimeFrame::Error(error) => return Err(server_error(error)),
            _ => {
                return Err(network(
                    "runtime sent a frame that is not part of the response",
                ));
            }
        }
    }
}

pub(super) fn server_error(error: FetchProtocolErrorFrame) -> FetchError {
    let kind = match error.code {
        ErrorCode::Auth | ErrorCode::Quota => FetchErrorKind::Auth,
        ErrorCode::Policy => FetchErrorKind::Policy,
        ErrorCode::Timeout => FetchErrorKind::Timeout,
        ErrorCode::Network | ErrorCode::Protocol => FetchErrorKind::NetworkProtocol,
        ErrorCode::Internal => FetchErrorKind::OutputIo,
    };
    // The text is the same whoever notices first that the time is over.
    let message = match error.code {
        ErrorCode::Timeout => error.message,
        _ => format!("fetch runtime rejected request: {}", error.message),
    };
    FetchError::new(kind, message)
}

/// The runtime answers every request that it has read, unless it has gone itself.
pub(super) fn closed_without_reply(error: ProtocolError) -> FetchError {
    match &error {
        ProtocolError::Io(io_error)
            if matches!(
                io_error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            ) =>
        {
            network(NO_MORE_REQUESTS)
        }
        _ => protocol(error),
    }
}

pub(super) fn protocol(error: ProtocolError) -> FetchError {
    network(format!("fetch protocol failed: {error}"))
}

fn network(message: impl Into<String>) -> FetchError {
    FetchError::new(FetchErrorKind::NetworkProtocol, message)
}

/// The next program of a pipeline may stop reading when it has seen enough.
fn output_io(error: io::Error) -> FetchError {
    let kind = match error.kind() {
        io::ErrorKind::BrokenPipe => FetchErrorKind::BrokenPipe,
        _ => FetchErrorKind::OutputIo,
    };
    FetchError::new(kind, format!("output I/O failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_error_codes_map_to_documented_exit_codes() {
        for (code, exit) in [
            (ErrorCode::Policy, 65),
            (ErrorCode::Internal, 70),
            (ErrorCode::Timeout, 28),
            (ErrorCode::Auth, 69),
            (ErrorCode::Quota, 69),
            (ErrorCode::Network, 69),
            (ErrorCode::Protocol, 69),
        ] {
            let error = server_error(FetchProtocolErrorFrame {
                protocol_version: FETCH_PROTOCOL_VERSION,
                code,
                message: "rejected".to_string(),
            });
            assert_eq!(error.exit_code() as i32, exit, "{code:?}");
        }
    }
}
