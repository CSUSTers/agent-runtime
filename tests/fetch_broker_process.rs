#![cfg(target_os = "linux")]

use std::{
    io::{Read as _, Write as _},
    os::unix::net::UnixStream,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn connect(path: &std::path::Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(path) {
            Ok(stream) => return stream,
            Err(error) if Instant::now() > deadline => panic!("broker does not listen: {error}"),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[test]
fn broker_writes_its_counters_to_the_log_at_shutdown() {
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        // Unlike eprintln!, this is visible without --nocapture.
        let _ = writeln!(
            std::io::stderr(),
            "SKIP: the broker does not accept root as its peer"
        );
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    std::fs::write(path("key"), [b'k'; 32]).unwrap();
    let mut broker = Command::new(env!("CARGO_BIN_EXE_agent-fetch-broker"))
        .env_clear()
        .env("AGENT_FETCH_ENABLED", "true")
        .env("AGENT_FETCH_SOCKET", path("socket"))
        .env("AGENT_FETCH_HMAC_KEY_FILE", path("key"))
        .env("AGENT_FETCH_AUDIT_PATH", path("audit.jsonl"))
        .env("AGENT_FETCH_PEER_UID", uid.to_string())
        .env(
            "AGENT_FETCH_PEER_GID",
            unsafe { libc::getegid() }.to_string(),
        )
        .env("AGENT_FETCH_DENY_CIDRS", "10.0.0.0/8")
        .env("AGENT_FETCH_DNS_SERVERS", "127.0.0.1:53")
        .env("AGENT_FETCH_POLICY_VERSION", "test")
        .env("AGENT_FETCH_PRE_AUTH_CONNECTIONS", "1")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // The first connection occupies the only slot, so the broker turns the second one away.
    let first = connect(&path("socket"));
    let mut second = connect(&path("socket"));
    assert_eq!(second.read(&mut [0]).unwrap(), 0);
    drop(first);
    unsafe { libc::kill(broker.id() as libc::pid_t, libc::SIGTERM) };

    let mut log = String::new();
    broker
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut log)
        .unwrap();
    assert!(broker.wait().unwrap().success(), "{log}");
    let counters = log
        .lines()
        .filter_map(|line| line.strip_prefix("agent-fetch-broker: counters "))
        .next_back()
        .unwrap_or_else(|| panic!("no counters in {log}"));
    let counters: serde_json::Value = serde_json::from_str(counters).unwrap();
    assert_eq!(counters["rejected_pre_auth"], 1, "{log}");
}
