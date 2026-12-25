//! The sessions of a command end with it, and all sessions end with the runtime.
#![cfg(target_os = "linux")]

#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::fetch_protocol::{read_client_frame, read_local_runtime_frame};
use proxy::Command;
use std::time::Duration;
use tokio::{net::UnixStream, time::timeout};

const LONG: Duration = Duration::from_secs(10);
const LONG_MS: u64 = 60_000;

/// A request that has reached the broker. Returns both ends.
async fn running(command: &Command) -> [UnixStream; 2] {
    let local = command.request(LONG_MS).unwrap();
    [local, timeout(LONG, command.accept()).await.unwrap()]
}

async fn assert_ended([mut local, mut broker]: [UnixStream; 2]) {
    timeout(LONG, async {
        read_local_runtime_frame(&mut local).await.unwrap_err();
        read_client_frame(&mut broker).await.unwrap_err();
    })
    .await
    .expect("the session still runs");
}

#[tokio::test]
async fn two_places_can_wait_for_the_end_of_a_command() {
    let command = Command::new(2, 20);
    let session = running(&command).await;
    let lifecycle = &command.launch.lifecycle;
    let (first, second) = tokio::join!(lifecycle.revoke_and_wait(), lifecycle.revoke_and_wait());
    first.unwrap();
    second.unwrap();
    assert_ended(session).await;
}

#[tokio::test]
async fn shutdown_ends_the_sessions_of_all_commands() {
    let command = Command::new(2, 20);
    let session = running(&command).await;
    let other = command.another_launch();
    command.proxy.shutdown().await.unwrap();
    assert_ended(session).await;
    // Neither command can start new ones.
    for source in [&command.launch, &other] {
        timeout(LONG, async {
            while command.request_from(source, LONG_MS).is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the runtime still takes requests");
    }
    let late = command.another_launch();
    late.lifecycle.revoke_and_wait().await.unwrap();
}
