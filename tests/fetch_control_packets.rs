//! What the runtime accepts at descriptor 4 of a command.
#![cfg(target_os = "linux")]

#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::{
    fetch_protocol::read_local_runtime_frame, runtime_fetch_proxy::MAX_COMMAND_CONTROL_PACKET_BYTES,
};
use proxy::{Command, packet};
use rustix::net::{AddressFamily, SocketType, socket};
use std::{
    fs::File,
    os::{
        fd::{AsFd as _, OwnedFd},
        unix::net::UnixDatagram,
    },
    time::Duration,
};
use tokio::{
    net::{TcpListener, UnixStream},
    time::timeout,
};

const LONG: Duration = Duration::from_secs(10);

/// The packet with spaces at its end, which are valid JSON.
fn padded(length: usize) -> Vec<u8> {
    let mut packet = packet(10_000);
    packet.resize(length, b' ');
    packet
}

#[tokio::test]
async fn a_packet_needs_exactly_one_descriptor_and_a_limited_length() {
    let command = Command::new(2, 20);
    let too_long = padded(MAX_COMMAND_CONTROL_PACKET_BYTES + 1);
    for (payload, descriptors) in [
        (packet(10_000), 0),
        (packet(10_000), 2),
        (packet(10_000), 64),
        (too_long, 1),
    ] {
        let (mut local, transferred) = UnixStream::pair().unwrap();
        let sent = vec![transferred.as_fd(); descriptors];
        command.send_packet(&payload, &sent).unwrap();
        drop(transferred);
        // Every copy of the other end is closed, without an answer.
        timeout(LONG, read_local_runtime_frame(&mut local))
            .await
            .expect("a descriptor is still open")
            .unwrap_err();
    }

    let (_local, transferred) = UnixStream::pair().unwrap();
    let longest = padded(MAX_COMMAND_CONTROL_PACKET_BYTES);
    command
        .send_packet(&longest, &[transferred.as_fd()])
        .unwrap();
    // The first request that reaches the broker is this one.
    timeout(LONG, command.accept()).await.unwrap();
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn the_descriptor_must_be_a_connected_unix_stream_socket() {
    let command = Command::new(2, 20);
    let file: OwnedFd = File::open("/dev/null").unwrap().into();
    let datagram: OwnedFd = UnixDatagram::unbound().unwrap().into();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp: OwnedFd = tcp.into_std().unwrap().into();
    let unconnected = socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
    for wrong in [file, datagram, tcp, unconnected] {
        command
            .send_packet(&packet(10_000), &[wrong.as_fd()])
            .unwrap();
    }
    timeout(Duration::from_millis(100), command.broker.accept())
        .await
        .expect_err("a session was started");

    let _local = command.request(10_000).unwrap();
    timeout(LONG, command.accept()).await.unwrap();
    command.launch.lifecycle.revoke_and_wait().await.unwrap();
}
