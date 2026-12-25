#![cfg(target_os = "linux")]

#[path = "support/broker.rs"]
mod broker;
#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::fetch_protocol::{
    BrokerFrame, ErrorCode, LocalClientFrame, LocalRuntimeFrame, read_local_runtime_frame,
    write_broker_frame, write_local_client_frame,
};
use broker::{Broker, config, response};
use futures_util::StreamExt as _;
use proxy::{Command, answer};
use std::{os::fd::AsFd as _, time::Duration};
use tokio::{net::UnixStream, time::timeout};

const LONG: Duration = Duration::from_secs(10);
const LONG_MS: u64 = 10_000;

/// No session reaches the broker in this time.
async fn assert_quiet(command: &Command) {
    timeout(Duration::from_millis(100), command.broker.accept())
        .await
        .expect_err("another session reached the broker");
}

async fn next_frame(local: &mut UnixStream) -> LocalRuntimeFrame {
    timeout(LONG, read_local_runtime_frame(local))
        .await
        .unwrap()
        .unwrap()
}

async fn finish(local: &mut UnixStream) {
    assert_eq!(next_frame(local).await, LocalRuntimeFrame::Continue);
    write_local_client_frame(local, &LocalClientFrame::BodyEnd)
        .await
        .unwrap();
    assert!(matches!(
        next_frame(local).await,
        LocalRuntimeFrame::ResponseHead(_)
    ));
    assert!(matches!(
        next_frame(local).await,
        LocalRuntimeFrame::ResponseEnd(_)
    ));
}

#[tokio::test]
async fn requests_beyond_the_concurrency_wait_for_their_turn() {
    let command = Command::new(2, 20);
    let mut waiting = (0..5)
        .map(|_| command.request(LONG_MS).unwrap())
        .collect::<Vec<_>>();
    let mut running = vec![command.accept().await, command.accept().await];
    for left in (0..5).rev() {
        if left >= 2 {
            assert_quiet(&command).await;
        }
        let mut broker = running.remove(0);
        // Which of the requests came first is not fixed.
        let answered = async {
            let (local, index, _) = futures_util::future::select_all(
                waiting.iter().map(|local| Box::pin(local.readable())),
            )
            .await;
            local.unwrap();
            index
        };
        let (index, ()) = tokio::join!(answered, async {
            write_broker_frame(&mut broker, &BrokerFrame::Continue)
                .await
                .unwrap();
        });
        let mut local = waiting.remove(index);
        assert_eq!(next_frame(&mut local).await, LocalRuntimeFrame::Continue);
        write_local_client_frame(&mut local, &LocalClientFrame::Cancel)
            .await
            .unwrap();
        if left >= 2 {
            running.push(timeout(LONG, command.accept()).await.unwrap());
        }
    }
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn the_configured_limits_of_the_command_apply() {
    let command = Command::new(3, 4);
    let mut locals = (0..4)
        .map(|_| command.request(LONG_MS).unwrap())
        .collect::<Vec<_>>();
    let mut brokers = Vec::new();
    for _ in 0..3 {
        brokers.push(timeout(LONG, command.accept()).await.unwrap());
    }
    assert_quiet(&command).await;

    // The runtime takes four requests and then closes its end. A process that another test starts
    // can keep a copy of it open for a moment.
    let refused = timeout(LONG, async {
        loop {
            match command.request(LONG_MS) {
                Ok(_) => tokio::task::yield_now().await,
                Err(error) => break error,
            }
        }
    });
    let error = refused.await.expect("the runtime still takes requests");
    assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    assert_quiet(&command).await;

    drop(locals.drain(..));
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn malformed_requests_count_as_well() {
    let command = Command::new(2, 3);
    let (_local, transferred) = UnixStream::pair().unwrap();
    for _ in 0..3 {
        command.send_packet(b"{}", &[transferred.as_fd()]).unwrap();
    }
    let refused = timeout(LONG, async {
        while command.send_packet(b"{}", &[transferred.as_fd()]).is_ok() {
            tokio::task::yield_now().await;
        }
    });
    refused.await.expect("the runtime still takes requests");
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn a_request_that_gives_up_while_waiting_never_reaches_the_broker() {
    let command = Command::new(1, 20);
    let mut running = command.request(LONG_MS).unwrap();
    let mut broker = command.accept().await;

    let mut timed_out = command.request(100).unwrap();
    assert!(matches!(
        next_frame(&mut timed_out).await,
        LocalRuntimeFrame::Error(error) if error.code == ErrorCode::Timeout
    ));
    let mut canceled = command.request(LONG_MS).unwrap();
    write_local_client_frame(&mut canceled, &LocalClientFrame::Cancel)
        .await
        .unwrap();
    assert!(matches!(
        next_frame(&mut canceled).await,
        LocalRuntimeFrame::Error(_)
    ));
    drop(command.request(LONG_MS).unwrap());

    tokio::join!(answer(&mut broker, &[], b""), finish(&mut running));
    assert_quiet(&command).await;

    // The turn is free again.
    let mut next = command.request(LONG_MS).unwrap();
    let mut broker = timeout(LONG, command.accept()).await.unwrap();
    tokio::join!(answer(&mut broker, &[], b""), finish(&mut next));
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn too_many_waiting_requests_are_refused_with_a_reason() {
    let command = Command::new(1, 1000);
    let mut locals = (0..34)
        .map(|_| command.request(LONG_MS).unwrap())
        .collect::<Vec<_>>();
    let refused = locals.last_mut().unwrap();
    let LocalRuntimeFrame::Error(error) = next_frame(refused).await else {
        panic!("the last request was not refused");
    };
    assert_eq!(error.code, ErrorCode::Network);
    assert!(error.message.contains("too many"), "{}", error.message);
    for waiting in &mut locals[..33] {
        let frame = read_local_runtime_frame(waiting);
        assert!(futures_util::FutureExt::now_or_never(frame).is_none());
    }

    timeout(LONG, command.launch.lifecycle.revoke_and_wait())
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn five_fetch_commands_at_once_all_succeed() {
    let command = Command::new(2, 20);
    let children = (0..5)
        .map(|_| command.fetch(&["https://public.example/"]).spawn().unwrap())
        .collect::<Vec<_>>();
    let mut brokers = futures_util::stream::FuturesUnordered::new();
    for _ in 0..5 {
        // Only the end of a running request lets the next one through.
        if brokers.len() == 2 {
            assert_quiet(&command).await;
            brokers.next().await.unwrap();
        }
        let mut broker = timeout(LONG, command.accept()).await.unwrap();
        brokers.push(async move { answer(&mut broker, &[], b"done").await });
    }
    while brokers.next().await.is_some() {}
    for child in children {
        let output = child.wait_with_output().await.unwrap();
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(output.stdout, b"done");
    }
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

/// `fetch` does not wait for the broker when it is aborted, and the next one starts at once.
#[tokio::test]
async fn a_request_right_after_an_aborted_one_is_accepted() {
    let command = Command::new(1, 20);
    let limits = config(&[("AGENT_FETCH_MAX_CONCURRENCY", "1")]);
    let responses = [response(200, &[], b"")];
    let broker = Broker::new(limits, responses).with_slow_audit(50);
    let mut aborted = command.request(LONG_MS).unwrap();
    let first = broker.serve(
        timeout(LONG, command.broker.accept())
            .await
            .unwrap()
            .unwrap()
            .0,
    );
    assert_eq!(next_frame(&mut aborted).await, LocalRuntimeFrame::Continue);

    let mut next = command.request(LONG_MS).unwrap();
    write_local_client_frame(&mut aborted, &LocalClientFrame::Cancel)
        .await
        .unwrap();
    let second = broker.serve(
        timeout(LONG, command.broker.accept())
            .await
            .unwrap()
            .unwrap()
            .0,
    );
    finish(&mut next).await;

    first.await.unwrap();
    second.await.unwrap();
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn the_fetch_command_explains_that_the_requests_are_used_up() {
    let command = Command::new(2, 3);
    let children = (0..8)
        .map(|_| command.fetch(&["https://public.example/"]).spawn().unwrap())
        .collect::<Vec<_>>();
    for _ in 0..3 {
        let mut broker = timeout(LONG, command.accept()).await.unwrap();
        answer(&mut broker, &[], b"").await;
    }
    let mut succeeded = 0;
    for child in children {
        let output = timeout(LONG, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        if output.status.success() {
            succeeded += 1;
            continue;
        }
        assert_eq!(output.status.code(), Some(69));
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(message.contains("used up"), "{message}");
    }
    assert_eq!(succeeded, 3);

    let late = command.fetch(&["https://public.example/"]).output().await;
    let message = String::from_utf8(late.unwrap().stderr).unwrap();
    assert!(message.contains("used up"), "{message}");
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn the_timeout_of_the_fetch_command_includes_the_wait() {
    let command = Command::new(1, 20);
    let _running = command.request(LONG_MS).unwrap();
    let _broker = command.accept().await;
    let output = command
        .fetch(&["--timeout=200ms", "https://public.example/"])
        .output();
    let output = timeout(LONG, output).await.unwrap().unwrap();
    assert_eq!(output.status.code(), Some(28), "{output:?}");
    assert_quiet(&command).await;
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}
