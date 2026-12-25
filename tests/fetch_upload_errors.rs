//! What a command sees when a request fails before its body has been sent.
#![cfg(target_os = "linux")]

#[path = "support/broker.rs"]
mod broker;
#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::fetch_protocol::{
    BrokerFrame, ClientFrame, FrameReader, write_broker_frame, write_client_frame,
};
use broker::{Broker, config};
use bytes::Bytes;
use proxy::Command;
use std::{
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{io::AsyncWriteExt as _, time::timeout};

const LONG: Duration = Duration::from_secs(10);
const PRIVATE: &str = "http://10.0.0.1/";

/// Runs the fetch command. Its standard input stays open and empty.
async fn upload(command: &Command, broker: &Broker, args: &[&str]) -> Output {
    let mut child = command.fetch(args).stdin(Stdio::piped()).spawn().unwrap();
    let _stdin = child.stdin.take().unwrap();
    timeout(LONG, async {
        let session = broker.serve(command.broker.accept().await.unwrap().0);
        let output = child.wait_with_output().await.unwrap();
        session.await.unwrap();
        output
    })
    .await
    .expect("fetch waits for more input")
}

fn stderr(output: &Output) -> &str {
    std::str::from_utf8(&output.stderr).unwrap()
}

#[tokio::test]
async fn a_rejected_upload_ends_without_waiting_for_more_input() {
    let command = Command::new(2, 20);
    let broker = Broker::new(config(&[]), []);
    let output = upload(&command, &broker, &["POST", PRIVATE, "--raw", "@-"]).await;
    assert_eq!(output.status.code(), Some(65), "{output:?}");
    assert!(stderr(&output).contains("policy"), "{output:?}");
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn a_small_upload_always_reports_why_it_was_rejected() {
    let command = Command::new(2, 100);
    let broker = Broker::new(config(&[("AGENT_FETCH_MAX_REQUESTS", "100")]), []);
    for _ in 0..40 {
        let output = upload(&command, &broker, &["POST", PRIVATE, "a=b"]).await;
        assert_eq!(output.status.code(), Some(65), "{output:?}");
    }
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn a_dropped_read_keeps_the_part_of_the_frame_that_has_arrived() {
    let mut wire = Vec::new();
    let chunk = BrokerFrame::ResponseChunk(Bytes::from_static(b"payload"));
    write_broker_frame(&mut wire, &chunk).await.unwrap();
    write_broker_frame(&mut wire, &BrokerFrame::Continue)
        .await
        .unwrap();

    let (mut writer, reader) = tokio::io::duplex(64);
    let mut frames = FrameReader::new(reader);
    let mut received = Vec::new();
    for byte in wire {
        writer.write_all(&[byte]).await.unwrap();
        // The future is dropped after every byte.
        if let Some(frame) = futures_util::FutureExt::now_or_never(frames.broker_frame()) {
            received.push(frame.unwrap());
        }
    }
    assert_eq!(received, [chunk, BrokerFrame::Continue]);
}

#[tokio::test]
async fn an_answer_during_the_upload_does_not_damage_the_rest_of_it() {
    // The upstream answers after the first bytes, the client still sends its body.
    let broker =
        Broker::new(config(&[]), [broker::response(200, &[], b"early")]).without_reading_the_body();
    let mut request = broker::request("POST", "https://public.example/");
    request.declared_body_bytes = Some(8);
    let (mut client, session) = broker.send(request, 1024).await;
    let mut wire = Vec::new();
    let chunk = ClientFrame::BodyChunk(Bytes::from_static(b"complete"));
    write_client_frame(&mut wire, &chunk).await.unwrap();
    write_client_frame(&mut wire, &ClientFrame::BodyEnd)
        .await
        .unwrap();
    client.write_all(&wire[..3]).await.unwrap();
    while broker.requests.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    client.write_all(&wire[3..]).await.unwrap();

    let mut frames = FrameReader::new(&mut client);
    assert_eq!(frames.broker_frame().await.unwrap(), BrokerFrame::Continue);
    let head = frames.broker_frame().await.unwrap();
    assert!(matches!(head, BrokerFrame::ResponseHead(_)), "{head:?}");
    timeout(LONG, async {
        while !matches!(
            frames.broker_frame().await.unwrap(),
            BrokerFrame::ResponseEnd(_)
        ) {}
    })
    .await
    .unwrap();
    session.await.unwrap();
}
