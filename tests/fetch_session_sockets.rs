//! Sessions that wait for their client.
#![cfg(target_os = "linux")]

#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::{
    fetch_protocol::{
        BrokerFrame, ErrorCode, FETCH_PROTOCOL_VERSION, FetchResponseHead, LocalClientFrame,
        LocalRuntimeFrame, MAX_BODY_FRAME_BYTES, read_local_runtime_frame, write_broker_frame,
        write_local_client_frame,
    },
    runtime_fetch_proxy::CommandControlPacket,
};
use proxy::{Command, answer, packet};
use std::{
    os::{fd::AsFd as _, unix::net::UnixStream as BlockingStream},
    sync::mpsc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
    task::JoinHandle,
};

/// Runs a test on one worker thread, and watches the time from outside.
fn on_one_worker(test: impl Future<Output = ()> + Send + 'static) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (sender, finished) = mpsc::channel();
    runtime.spawn(async move {
        test.await;
        sender.send(()).unwrap();
    });
    let result = finished.recv_timeout(Duration::from_secs(10));
    // Does not wait for the worker thread.
    runtime.shutdown_background();
    result.expect("the test has failed, or its worker thread is blocked");
}

/// Starts a request with a timeout of half a second. Returns the end of the command and that of the
/// broker, both after `Continue`, and the copy of the socket that the runtime uses.
async fn start(command: &Command, method: &str) -> (UnixStream, UnixStream, BlockingStream) {
    let mut packet: CommandControlPacket = serde_json::from_slice(&packet(500)).unwrap();
    packet.request.method = method.to_string();
    let (mut local, transferred) = UnixStream::pair().unwrap();
    command
        .send_packet(
            &serde_json::to_vec(&packet).unwrap(),
            &[transferred.as_fd()],
        )
        .unwrap();
    let mut broker = command.accept().await;
    write_broker_frame(&mut broker, &BrokerFrame::Continue)
        .await
        .unwrap();
    let frame = read_local_runtime_frame(&mut local).await.unwrap();
    assert_eq!(frame, LocalRuntimeFrame::Continue);

    let transferred = transferred.into_std().unwrap();
    transferred.set_nonblocking(false).unwrap();
    (local, broker, transferred)
}

/// Sends a response without an end, until the end of the session closes the connection.
fn respond(mut broker: UnixStream) -> JoinHandle<()> {
    tokio::spawn(async move {
        let head = BrokerFrame::ResponseHead(FetchResponseHead {
            protocol_version: FETCH_PROTOCOL_VERSION,
            status: 200,
            reason: "OK".to_string(),
            headers: Vec::new(),
        });
        write_broker_frame(&mut broker, &head).await.unwrap();
        let chunk = BrokerFrame::ResponseChunk(vec![b'x'; MAX_BODY_FRAME_BYTES].into());
        while write_broker_frame(&mut broker, &chunk).await.is_ok() {}
    })
}

async fn request_of_another_command(command: &Command) {
    let other = command.another_launch();
    let mut local = command.request_from(&other, 10_000).unwrap();
    let mut broker = command.accept().await;
    tokio::join!(answer(&mut broker, &[], b"done"), async {
        let frame = read_local_runtime_frame(&mut local).await.unwrap();
        assert_eq!(frame, LocalRuntimeFrame::Continue);
        write_local_client_frame(&mut local, &LocalClientFrame::BodyEnd)
            .await
            .unwrap();
        while !matches!(
            read_local_runtime_frame(&mut local).await.unwrap(),
            LocalRuntimeFrame::ResponseEnd(_)
        ) {}
    });
}

#[test]
fn a_session_that_waits_for_the_rest_of_a_frame_delays_no_other() {
    on_one_worker(async {
        for method in ["GET", "CONNECT"] {
            let command = Command::with_tunnels("public");
            let (mut local, _broker, _transferred) = start(&command, method).await;
            // The header of a body chunk of one byte.
            local.write_all(&[0x21, 0, 0, 0, 1]).await.unwrap();

            request_of_another_command(&command).await;
            let frame = read_local_runtime_frame(&mut local).await.unwrap();
            assert!(
                matches!(&frame, LocalRuntimeFrame::Error(error) if error.code == ErrorCode::Timeout),
                "{method}: {frame:?}"
            );
        }
    });
}

#[test]
fn a_session_that_waits_for_its_reader_delays_no_other() {
    on_one_worker(async {
        for method in ["GET", "CONNECT"] {
            let command = Command::with_tunnels("public");
            let (mut local, broker, _transferred) = start(&command, method).await;
            write_local_client_frame(&mut local, &LocalClientFrame::BodyEnd)
                .await
                .unwrap();
            let response = respond(broker);

            request_of_another_command(&command).await;
            response.await.unwrap();
        }
    });
}

/// The client would read an error after a part of a frame as the rest of it.
#[tokio::test]
async fn nothing_follows_an_interrupted_frame() {
    let command = Command::with_tunnels("public");
    for cancel in [false, true] {
        let (mut local, broker, transferred) = start(&command, "CONNECT").await;
        drop(transferred);
        let response = respond(broker);
        if cancel {
            // The session waits for its reader then.
            tokio::time::sleep(Duration::from_millis(100)).await;
            write_local_client_frame(&mut local, &LocalClientFrame::Cancel)
                .await
                .unwrap();
        }
        response.await.unwrap();

        let mut received = Vec::new();
        local.read_to_end(&mut received).await.unwrap();
        assert_eq!(received.last(), Some(&b'x'), "canceled: {cancel}");
    }
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}
