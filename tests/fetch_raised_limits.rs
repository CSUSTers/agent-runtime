//! The fetch command, the proxy and the broker together, with higher limits than by default.
#![cfg(target_os = "linux")]

#[path = "support/broker.rs"]
mod broker;
#[path = "support/proxy.rs"]
mod proxy;

use broker::{Broker, config, response};
use proxy::Command;
use std::{process::Output, sync::atomic::Ordering, time::Duration};
use tokio::time::timeout;

const URL: &str = "https://public.example/";

async fn fetch(command: &Command, broker: &Broker, args: &[&str]) -> Output {
    let child = command.fetch(args).spawn().unwrap();
    let output = child.wait_with_output();
    tokio::pin!(output);
    timeout(Duration::from_secs(30), async {
        tokio::select! {
            biased;
            output = &mut output => output,
            stream = command.broker.accept() => {
                let session = broker.serve(stream.unwrap().0);
                let output = output.await;
                session.await.unwrap();
                output
            }
        }
    })
    .await
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn a_command_can_make_fifty_requests() {
    let command = Command::new(4, 50);
    let broker = Broker::new(
        config(&[
            ("AGENT_FETCH_MAX_CONCURRENCY", "4"),
            ("AGENT_FETCH_MAX_REQUESTS", "50"),
        ]),
        (0..51).map(|_| response(200, &[], b"done")),
    );
    for number in 1..=50 {
        let output = fetch(&command, &broker, &[URL]).await;
        assert!(output.status.success(), "request {number}: {output:?}");
        assert_eq!(output.stdout, b"done");
    }
    let output = fetch(&command, &broker, &[URL]).await;
    assert_eq!(output.status.code(), Some(69));
    assert_eq!(broker.requests.lock().unwrap().len(), 50);
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn a_raised_upload_limit_reaches_the_fetch_command() {
    let directory = tempfile::tempdir().unwrap();
    let upload = |name: &str, bytes: usize| {
        let path = directory.path().join(name);
        std::fs::write(&path, vec![b'x'; bytes]).unwrap();
        format!("@{}", path.display())
    };
    let ten = upload("ten", 10 * 1024 * 1024);
    let seventeen = upload("seventeen", 17 * 1024 * 1024);

    let command = Command::with_request_bytes(2, 20, 16 * 1024 * 1024);
    let broker = Broker::new(
        config(&[
            ("AGENT_FETCH_REQUEST_BODY_MAX_BYTES", "16777216"),
            ("AGENT_FETCH_TOTAL_TIMEOUT_MS", "60000"),
        ]),
        [response(200, &[], b"stored")],
    );
    let args = |file| ["PUT", URL, "--timeout=60s", "--raw", file];
    let output = fetch(&command, &broker, &args(&ten)).await;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"stored");
    assert_eq!(
        broker.uploaded_bytes.load(Ordering::Relaxed),
        10 * 1024 * 1024
    );

    let output = fetch(&command, &broker, &args(&seventeen)).await;
    assert_eq!(output.status.code(), Some(65));
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains("16777216"), "{message}");
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}
