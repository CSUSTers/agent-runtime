//! Sockets of commands in the namespace sandbox.
#![cfg(target_os = "linux")]

use agent_runtime::sandbox::{SeccompProfile, apply_untrusted_seccomp_with};
use rustix::net::sockopt::set_socket_linger;
use std::{
    io::Write as _,
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};

#[test]
fn closing_a_socket_never_waits() {
    // Only this thread is limited like a command.
    std::thread::spawn(|| {
        apply_untrusted_seccomp_with(SeccompProfile::StrictNamespace).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _peer = listener.accept().unwrap();
        socket.set_nonblocking(true).unwrap();
        while socket.write(&[0; 65536]).is_ok() {}
        // Programs depend on the success of this call, even to turn it off.
        set_socket_linger(&socket, Some(Duration::from_secs(5))).unwrap();

        let start = Instant::now();
        drop(socket);
        assert!(start.elapsed() < Duration::from_secs(1));
    })
    .join()
    .unwrap();
}
