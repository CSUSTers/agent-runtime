//! Different failures of the broker have different texts in the fetch command.
#![cfg(target_os = "linux")]

#[path = "support/broker.rs"]
mod broker;
#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::fetch_protocol::{ErrorCode, FETCH_PROTOCOL_VERSION, FetchProtocolErrorFrame};
use broker::{Broker, config, response};
use proxy::Command;
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt as _, time::timeout};

const URL: &str = "https://public.example/";

/// Returns the exit code and the error output.
async fn fetch(command: &Command, broker: &Broker, args: &[&str]) -> (i32, String) {
    let child = command.fetch(args).spawn().unwrap();
    timeout(Duration::from_secs(30), async {
        let session = broker.serve(command.broker.accept().await.unwrap().0);
        let output = child.wait_with_output().await.unwrap();
        session.await.unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        (output.status.code().unwrap(), stderr)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_lower_limit_of_the_broker_applies_and_is_named() {
    let command = Command::new(2, 20);
    let broker = Broker::new(
        config(&[("AGENT_FETCH_MAX_REQUESTS", "10")]),
        (0..11).map(|_| response(200, &[], b"done")),
    );
    for number in 1..=10 {
        let (exit, stderr) = fetch(&command, &broker, &[URL]).await;
        assert_eq!(exit, 0, "request {number}: {stderr}");
    }
    let (exit, stderr) = fetch(&command, &broker, &[URL]).await;
    assert_eq!(exit, 69);
    assert!(stderr.contains("all of its 10 fetch requests"), "{stderr}");
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn policy_rejections_tell_the_reason_but_no_address() {
    let command = Command::new(2, 20);
    let broker = Broker::new(config(&[]), []);
    for (url, reason) in [
        ("http://user@public.example/", "URL user information"),
        ("http://10.1.2.3/", "restricted address"),
        ("ftp://public.example/", "only HTTP and HTTPS"),
    ] {
        let (exit, stderr) = fetch(&command, &broker, &[url]).await;
        assert_eq!(exit, 65, "{stderr}");
        assert!(
            stderr.contains("broker policy rejected the request: "),
            "{stderr}"
        );
        assert!(stderr.contains(reason), "{stderr}");
        assert!(!stderr.contains("10.1.2.3"), "{stderr}");
    }
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn an_upload_that_times_out_has_one_text() {
    let command = Command::new(2, 20);
    let broker = Broker::new(config(&[("AGENT_FETCH_TOTAL_TIMEOUT_MS", "300")]), []);
    let args = ["POST", URL, "--raw", "@-"];
    let mut child = command.fetch(&args).stdin(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"part").await.unwrap();
    let session = broker.serve(command.broker.accept().await.unwrap().0);
    let by_broker = timeout(Duration::from_secs(10), child.wait_with_output());
    let by_broker = by_broker.await.unwrap().unwrap();
    session.await.unwrap();

    let broker = Broker::new(config(&[]), []);
    let args = ["POST", URL, "--timeout=300ms", "--raw", "@-"];
    let mut child = command.fetch(&args).stdin(Stdio::piped()).spawn().unwrap();
    let _stdin = child.stdin.take().unwrap();
    let session = broker.serve(command.broker.accept().await.unwrap().0);
    let by_command = child.wait_with_output().await.unwrap();
    session.await.unwrap();

    for output in [by_broker, by_command] {
        assert_eq!(output.status.code(), Some(28), "{output:?}");
        assert_eq!(output.stderr, b"fetch: fetch timed out\n");
    }
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn a_timeout_that_the_broker_shortens_is_explained() {
    let command = Command::new(2, 20);
    let broker = Broker::new(config(&[("AGENT_FETCH_TOTAL_TIMEOUT_MS", "300")]), []);
    let args = ["POST", URL, "--timeout=60s", "--raw", "@-"];
    let mut child = command.fetch(&args).stdin(Stdio::piped()).spawn().unwrap();
    // The upload does not end.
    let _stdin = child.stdin.take().unwrap();
    let session = broker.serve(command.broker.accept().await.unwrap().0);
    let output = timeout(Duration::from_secs(10), child.wait_with_output());
    let output = output.await.unwrap().unwrap();
    session.await.unwrap();

    let reason = "the broker does not allow more time for a request";
    assert_eq!(output.status.code(), Some(28), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("fetch: fetch timed out: {reason}\n")
    );
    assert_eq!(broker.audit.lock().unwrap()[1]["rejection_detail"], reason);
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

/// An older runtime does not know the code and ends the session with a protocol error.
#[test]
fn the_quota_code_has_a_stable_name() {
    let error = FetchProtocolErrorFrame {
        protocol_version: FETCH_PROTOCOL_VERSION,
        code: ErrorCode::Quota,
        message: String::new(),
    };
    assert_eq!(serde_json::to_value(error).unwrap()["code"], "quota");
}
