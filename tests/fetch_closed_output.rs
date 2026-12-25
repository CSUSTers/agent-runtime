//! `fetch` in a pipeline whose next program stops reading, like `fetch URL | head -n 1`.
#![cfg(target_os = "linux")]

#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::{
    fetch_cli::FetchExit,
    fetch_protocol::{
        BrokerFrame, ClientFrame, FETCH_PROTOCOL_VERSION, FetchResponseEnd, FetchResponseHead,
        MAX_BODY_FRAME_BYTES, ProtocolError, read_client_frame, write_broker_frame,
    },
};
use proxy::Command;
use std::time::Duration;
use tokio::{net::UnixStream, time::timeout};

const URL: &str = "https://public.example/";
const LONG: Duration = Duration::from_secs(10);

/// Fails when `fetch` does not take the whole response.
async fn respond(mut broker: UnixStream, status: u16, chunks: usize) -> Result<(), ProtocolError> {
    write_broker_frame(&mut broker, &BrokerFrame::Continue).await?;
    let request = read_client_frame(&mut broker).await?;
    assert_eq!(request, ClientFrame::BodyEnd);
    let head = BrokerFrame::ResponseHead(FetchResponseHead {
        protocol_version: FETCH_PROTOCOL_VERSION,
        status,
        reason: "Reason".to_string(),
        headers: vec![("x-first".to_string(), "1".to_string())],
    });
    write_broker_frame(&mut broker, &head).await?;
    let chunk = vec![b'x'; MAX_BODY_FRAME_BYTES];
    for _ in 0..chunks {
        write_broker_frame(
            &mut broker,
            &BrokerFrame::ResponseChunk(chunk.clone().into()),
        )
        .await?;
    }
    let end = BrokerFrame::ResponseEnd(FetchResponseEnd {
        protocol_version: FETCH_PROTOCOL_VERSION,
        body_bytes: (chunks * chunk.len()) as u64,
    });
    write_broker_frame(&mut broker, &end).await
}

#[tokio::test]
async fn a_reader_that_stops_is_no_error() {
    let command = Command::new(2, 20);
    // `2>&1` lets the headers go through the same pipe.
    for (arguments, both, chunks) in [
        (&[URL][..], false, 1),
        (&[URL], false, 64),
        (&["--headers", URL], true, 1),
    ] {
        let mut child = command.fetch(arguments).spawn().unwrap();
        drop(child.stdout.take());
        if both {
            drop(child.stderr.take());
        }
        let broker = timeout(LONG, command.accept()).await.unwrap();
        let _ = respond(broker, 200, chunks).await;

        let output = timeout(LONG, child.wait_with_output()).await.unwrap();
        let output = output.unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{arguments:?} {chunks}: {output:?}"
        );
        assert!(output.stderr.is_empty(), "{output:?}");
    }
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn the_response_counts_when_nobody_reads_the_headers() {
    let command = Command::new(2, 20);
    for (option, status, exit) in [
        ("--output=saved", 200, FetchExit::Success),
        ("--check-status", 404, FetchExit::HttpStatus),
    ] {
        let mut child = command.fetch(&["--headers", option, URL]).spawn().unwrap();
        drop(child.stderr.take());
        let broker = timeout(LONG, command.accept()).await.unwrap();
        let _ = respond(broker, status, 1).await;

        let output = timeout(LONG, child.wait_with_output()).await.unwrap();
        let output = output.unwrap();
        assert_eq!(output.status.code(), Some(exit as i32), "{output:?}");
    }
    let saved = std::fs::metadata(command.workspace().join("saved")).unwrap();
    assert_eq!(saved.len(), MAX_BODY_FRAME_BYTES as u64);
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn an_error_keeps_its_exit_code_when_nobody_reads_the_message() {
    let command = Command::new(2, 20);
    let mut child = command.fetch(&[URL]).spawn().unwrap();
    drop(child.stderr.take());
    drop(timeout(LONG, command.accept()).await.unwrap());

    let status = timeout(LONG, child.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(FetchExit::Unavailable as i32));
}
