//! `fetch proxy -- <command>` runs a command that reaches HTTPS sites through a proxy.
//!
//! The proxy only passes bytes on. The command could replace it, so every check is in the broker.

use super::{control, network, session};
use crate::{
    fetch_cli::{FetchError, FetchErrorKind, usage},
    fetch_limits::MAX_TIMEOUT,
    fetch_protocol::{
        FETCH_PROTOCOL_VERSION, FetchRequestHead, FrameReader, LocalClientFrame, LocalRuntimeFrame,
        MAX_BODY_FRAME_BYTES, write_local_client_frame,
    },
    runtime_fetch_proxy::CommandControlPacket,
};
use bytes::Bytes;
use std::{
    ffi::OsString,
    io::{self, Write as _},
    os::{fd::BorrowedFd, unix::process::ExitStatusExt as _},
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
        unix,
    },
    process::Command,
};

const USAGE: &str = "usage: fetch proxy -- <command> [arguments]";
const MAX_HEAD_BYTES: usize = 16 * 1024;

/// Returns the exit code of the command.
pub async fn run_proxy(mut command: Vec<OsString>) -> Result<i32, FetchError> {
    if command.first().is_some_and(|arg| arg == "--") {
        command.remove(0);
    }
    let (program, arguments) = command.split_first().ok_or_else(|| usage(USAGE))?;
    let control = control::control_fd()?;
    let listener = async {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        Ok::<_, io::Error>((listener, address))
    };
    let (listener, address) = listener.await.map_err(|error| {
        network(format!(
            "cannot listen on 127.0.0.1, which needs the namespace sandbox: {error}"
        ))
    })?;
    let proxy = format!("http://{address}");
    let mut child = Command::new(program)
        .args(arguments)
        .env("HTTPS_PROXY", &proxy)
        .env("https_proxy", &proxy)
        .spawn()
        .map_err(|error| {
            let program = program.to_string_lossy();
            FetchError::new(
                FetchErrorKind::OutputIo,
                format!("cannot run {program}: {error}"),
            )
        })?;
    loop {
        tokio::select! {
            status = child.wait() => {
                let status = status
                    .map_err(|error| network(format!("cannot wait for the command: {error}")))?;
                // Like a shell.
                let code = status.code().or(status.signal().map(|signal| 128 + signal));
                return Ok(code.expect("the command has ended"));
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted
                    .map_err(|error| network(format!("cannot accept a connection: {error}")))?;
                tokio::spawn(serve(stream, control));
            }
        }
    }
}

async fn serve(mut client: TcpStream, control: BorrowedFd<'static>) {
    // A client that goes away before the end of its head needs no answer.
    let Ok((target, early)) = read_head(&mut client).await else {
        return;
    };
    let Some(target) = target else {
        let reason = "only CONNECT is supported, use a https:// URL";
        return refuse(&mut client, "501 Not Implemented", reason).await;
    };
    let (mut frames, writer) = match open_tunnel(&target, control).await {
        Ok(tunnel) => tunnel,
        Err(error) => {
            // Many clients show only the status, so the reason is also on stderr.
            inform(&target, &error);
            let status = match error.kind() {
                FetchErrorKind::Policy => "403 Forbidden",
                _ => "502 Bad Gateway",
            };
            return refuse(&mut client, status, &error.to_string()).await;
        }
    };
    let established = b"HTTP/1.1 200 Connection established\r\n\r\n";
    if client.write_all(established).await.is_err() {
        return;
    }
    let (from_client, to_client) = client.into_split();
    let result = tokio::select! {
        result = download(&mut frames, to_client) => result,
        result = upload(from_client, writer, early) => result,
    };
    if let Err(error) = result {
        inform(&target, &error);
    }
}

/// Unlike eprintln!, this does not panic if nobody reads the message any more.
fn inform(target: &str, error: &FetchError) {
    let _ = writeln!(io::stderr(), "fetch proxy: {target}: {error}");
}

/// Returns the target of a CONNECT request, and what the client has sent after it.
async fn read_head(client: &mut TcpStream) -> io::Result<(Option<String>, Bytes)> {
    let mut head = Vec::new();
    let end = loop {
        if let Some(end) = head.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break end + 4;
        }
        if head.len() > MAX_HEAD_BYTES {
            return Ok((None, Bytes::new()));
        }
        if client.read_buf(&mut head).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    };
    let early = Bytes::copy_from_slice(&head[end..]);
    let request = String::from_utf8_lossy(&head[..end]);
    let mut words = request.lines().next().unwrap_or_default().split(' ');
    let target = match (words.next(), words.next()) {
        (Some("CONNECT"), Some(target)) => Some(target.to_string()),
        _ => None,
    };
    Ok((target, early))
}

async fn refuse(client: &mut TcpStream, status: &str, reason: &str) {
    let answer = format!(
        "HTTP/1.1 {status}\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reason}\n",
        reason.len() + 1
    );
    let _ = client.write_all(answer.as_bytes()).await;
}

async fn open_tunnel(
    target: &str,
    control: BorrowedFd<'static>,
) -> Result<(FrameReader<unix::OwnedReadHalf>, unix::OwnedWriteHalf), FetchError> {
    let packet = CommandControlPacket {
        protocol_version: FETCH_PROTOCOL_VERSION,
        request: FetchRequestHead {
            protocol_version: FETCH_PROTOCOL_VERSION,
            method: "CONNECT".to_string(),
            url: format!("https://{target}/"),
            headers: Vec::new(),
            follow: false,
            check_status: false,
            // The broker has a limit for the tunnel.
            timeout_ms: Some(MAX_TIMEOUT.as_millis() as u64),
            declared_body_bytes: None,
        },
        output_path: None,
    };
    let stream = control::create_and_transfer_session(control, &packet)?;
    let (reader, writer) = stream.into_split();
    let mut frames = FrameReader::new(reader);
    for expect_head in [false, true] {
        match frames
            .local_runtime_frame()
            .await
            .map_err(session::closed_without_reply)?
        {
            LocalRuntimeFrame::Continue if !expect_head => {}
            LocalRuntimeFrame::ResponseHead(_) if expect_head => {}
            LocalRuntimeFrame::Error(error) => return Err(session::server_error(error)),
            _ => return Err(network("runtime did not open the tunnel")),
        }
    }
    Ok((frames, writer))
}

async fn upload(
    mut client: OwnedReadHalf,
    mut runtime: unix::OwnedWriteHalf,
    early: Bytes,
) -> Result<(), FetchError> {
    let mut chunk = early;
    let mut buffer = vec![0; MAX_BODY_FRAME_BYTES];
    loop {
        // The runtime says in the other direction why it has closed the session.
        if !chunk.is_empty()
            && write_local_client_frame(&mut runtime, &LocalClientFrame::BodyChunk(chunk))
                .await
                .is_err()
        {
            break;
        }
        // After an error the client is gone, and `download` or its next write notices that.
        let length = client.read(&mut buffer).await.unwrap_or(0);
        if length == 0 {
            let _ = write_local_client_frame(&mut runtime, &LocalClientFrame::BodyEnd).await;
            break;
        }
        chunk = Bytes::copy_from_slice(&buffer[..length]);
    }
    std::future::pending().await
}

async fn download(
    frames: &mut FrameReader<unix::OwnedReadHalf>,
    mut client: OwnedWriteHalf,
) -> Result<(), FetchError> {
    loop {
        match frames
            .local_runtime_frame()
            .await
            .map_err(session::protocol)?
        {
            LocalRuntimeFrame::ResponseChunk(chunk) => {
                if client.write_all(&chunk).await.is_err() {
                    return Ok(());
                }
            }
            LocalRuntimeFrame::ResponseEnd(_) => return Ok(()),
            LocalRuntimeFrame::Error(error) => return Err(session::server_error(error)),
            _ => {
                return Err(network(
                    "runtime sent a frame that does not belong to a tunnel",
                ));
            }
        }
    }
}
