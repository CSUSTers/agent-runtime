//! What `fetch --output` leaves in the workspace.
#![cfg(target_os = "linux")]

#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::fetch_protocol::{
    BrokerFrame, ClientFrame, FETCH_PROTOCOL_VERSION, FetchResponseEnd, FetchResponseHead,
    read_client_frame, write_broker_frame,
};
use bytes::Bytes;
use proxy::Command;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::UnixStream, process::Child, time::timeout};

const URL: &str = "https://public.example/";
const LONG: Duration = Duration::from_secs(10);

/// Creates `out.txt` and starts a request that replaces it, up to the response.
async fn start(command: &Command) -> (PathBuf, UnixStream, Child) {
    let workspace = command.workspace();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("out.txt"), "old").unwrap();
    let child = command.fetch(&["--output", "out.txt", URL]).spawn();
    let mut broker = timeout(LONG, command.accept()).await.unwrap();
    send(&mut broker, BrokerFrame::Continue).await;
    assert_eq!(
        read_client_frame(&mut broker).await.unwrap(),
        ClientFrame::BodyEnd
    );
    (workspace, broker, child.unwrap())
}

async fn send(broker: &mut UnixStream, frame: BrokerFrame) {
    write_broker_frame(broker, &frame).await.unwrap();
}

fn end(body_bytes: u64) -> BrokerFrame {
    BrokerFrame::ResponseEnd(FetchResponseEnd {
        protocol_version: FETCH_PROTOCOL_VERSION,
        body_bytes,
    })
}

fn files(workspace: &Path) -> Vec<String> {
    std::fs::read_dir(workspace)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[tokio::test]
async fn a_response_without_a_head_does_not_replace_the_file() {
    let command = Command::new(2, 20);
    let (workspace, mut broker, child) = start(&command).await;
    send(&mut broker, end(0)).await;

    let output = timeout(LONG, child.wait_with_output()).await.unwrap();
    assert_eq!(output.unwrap().status.code(), Some(69));
    assert_eq!(files(&workspace), ["out.txt"]);
    assert_eq!(std::fs::read(workspace.join("out.txt")).unwrap(), b"old");
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn a_command_that_ends_during_the_download_leaves_the_file_as_it_was() {
    let command = Command::new(2, 20);
    let (workspace, mut broker, _child) = start(&command).await;
    let head = FetchResponseHead {
        protocol_version: FETCH_PROTOCOL_VERSION,
        status: 200,
        reason: "OK".to_string(),
        headers: Vec::new(),
    };
    send(&mut broker, BrokerFrame::ResponseHead(head)).await;
    send(
        &mut broker,
        BrokerFrame::ResponseChunk(Bytes::from_static(b"new")),
    )
    .await;
    timeout(LONG, async {
        while files(&workspace).len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("there is no temporary file");

    command.launch.lifecycle.revoke_and_wait().await.unwrap();

    // Files are written in threads of their own, which nothing waits for.
    timeout(LONG, async {
        while files(&workspace).len() > 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the temporary file is left");
    assert_eq!(std::fs::read(workspace.join("out.txt")).unwrap(), b"old");
}

#[tokio::test]
async fn an_output_path_with_a_backslash_is_named_as_the_reason() {
    let command = Command::new(2, 20);
    let output = command.fetch(&["--output", r"a\b", URL]).output();
    let output = timeout(LONG, output).await.unwrap().unwrap();
    assert_eq!(output.status.code(), Some(65), "{output:?}");
    let message = String::from_utf8(output.stderr).unwrap();
    assert!(message.contains("output path"), "{message}");
}

#[tokio::test]
async fn fetch_outside_of_a_command_says_where_it_works() {
    for variable in [None, Some("5")] {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_fetch"));
        command.arg(URL).env_clear();
        if let Some(value) = variable {
            command.env("AGENT_FETCH_CONTROL_FD", value);
        }
        let output = command.output().await.unwrap();
        assert_eq!(output.status.code(), Some(69), "{output:?}");
        let message = String::from_utf8(output.stderr).unwrap();
        assert!(message.contains("command that the runtime"), "{message}");
    }
}
