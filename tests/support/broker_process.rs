//! The program of the broker. All its files are in one directory.
use crate::sandbox::skip;
use std::{
    os::unix::net::UnixStream,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

pub const KEY: &[u8] = b"a key for the broker process that is long enough";

/// `None` after a visible notice if the test cannot run.
pub fn broker_command(directory: &Path) -> Option<Command> {
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    if uid == 0 {
        skip("the broker does not accept root as its peer");
        return None;
    }
    let path = |name: &str| directory.join(name);
    std::fs::write(path("key"), KEY).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-fetch-broker"));
    command
        .env_clear()
        .env("AGENT_FETCH_SOCKET", path("socket"))
        .env("AGENT_FETCH_HMAC_KEY_FILE", path("key"))
        .env("AGENT_FETCH_AUDIT_PATH", path("audit.jsonl"))
        .env("AGENT_FETCH_PEER_UID", uid.to_string())
        .env("AGENT_FETCH_PEER_GID", gid.to_string())
        // Nobody answers there.
        .env("AGENT_FETCH_DNS_SERVERS", "127.0.0.1:1")
        .env("AGENT_FETCH_POLICY_VERSION", "test");
    Some(command)
}

pub fn connect(path: &Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(path) {
            Ok(stream) => return stream,
            Err(error) if Instant::now() > deadline => panic!("broker does not listen: {error}"),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}
