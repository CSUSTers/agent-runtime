//! Starts the real program with configurations that it should refuse or explain.
#![cfg(target_os = "linux")]

#[path = "support/sandbox.rs"]
mod sandbox;

use std::{
    fs::File,
    io::{Read as _, Write as _},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

fn runtime(program: &mut Command, directory: &Path) {
    program
        .current_dir(directory)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("AGENT_RUNTIME_TOKEN", "token")
        .env("AGENT_RUNTIME_WORKSPACE_MAX_BYTES", "1000000")
        .env("AGENT_RUNTIME_SKILLS_ROOT", "")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
}

/// The answer of `/v1/status`, after which the program is stopped.
fn status(mut program: Command) -> String {
    // Two programs could get the same port.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    program.env("AGENT_RUNTIME_ADDR", addr.to_string());
    let mut child = program.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut response = String::new();
    while response.is_empty() && Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(addr) {
            let request = "GET /v1/status HTTP/1.1\r\nhost: test\r\nauthorization: Bearer token\r\nconnection: close\r\n\r\n";
            // This can fail: a process that another test starts at the same time still has a copy of
            // the listener for a moment.
            let _ = stream.write_all(request.as_bytes());
            let _ = stream.read_to_string(&mut response);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    response
}

#[test]
fn root_must_be_allowed() {
    if !sandbox::namespace_available() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let as_root = || {
        let mut program = Command::new("unshare");
        program
            .args(["--user", "--map-root-user"])
            .arg(env!("CARGO_BIN_EXE_agent-runtime"));
        runtime(&mut program, directory.path());
        program.env("AGENT_RUNTIME_BASH_ENABLED", "false");
        program
    };

    let output = as_root().output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("AGENT_RUNTIME_ALLOW_ROOT"), "{stderr}");

    let mut program = as_root();
    program.env("AGENT_RUNTIME_ALLOW_ROOT", "true");
    let status = status(program);
    assert!(status.contains(r#""ok":true"#), "{status}");
}

#[test]
fn the_runtime_works_when_its_log_cannot_be_written() {
    let directory = tempfile::tempdir().unwrap();
    let mut program = Command::new(env!("CARGO_BIN_EXE_agent-runtime"));
    runtime(&mut program, directory.path());
    let full = File::options().write(true).open("/dev/full").unwrap();
    program
        .env("AGENT_RUNTIME_BASH_ENABLED", "false")
        .stdout(full.try_clone().unwrap())
        .stderr(full);
    let status = status(program);
    assert!(status.contains(r#""ok":true"#), "{status}");
}

#[test]
fn missing_namespaces_are_no_reason_to_use_proot_by_default() {
    if !sandbox::namespace_available() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    // A user namespace in which no more of them can be created.
    let script = "echo 0 > /proc/sys/user/max_user_namespaces && exec \"$0\"";
    let mut program = Command::new("unshare");
    program
        .args(["--user", "--map-root-user", "sh", "-c", script])
        .arg(env!("CARGO_BIN_EXE_agent-runtime"));
    runtime(&mut program, directory.path());
    program
        .env("AGENT_RUNTIME_ALLOW_ROOT", "true")
        .env("AGENT_RUNTIME_CGROUP_MODE", "delegated");

    let status = status(program);

    for expected in [
        r#""ok":false"#,
        r#""bash_sandbox":"unavailable""#,
        r#""bash_sandbox_configured":"namespace""#,
        "NamespaceEnter: unshare: No space left on device",
        "AGENT_RUNTIME_BASH_SANDBOX must be auto or proot",
    ] {
        assert!(status.contains(expected), "{status}");
    }
}

#[test]
fn skills_directory_is_optional() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing");
    for skills_root in [None, Some(missing)] {
        let mut program = Command::new(env!("CARGO_BIN_EXE_agent-runtime"));
        runtime(&mut program, directory.path());
        program.env("AGENT_RUNTIME_BASH_ENABLED", "false");
        match skills_root {
            Some(path) => program.env("AGENT_RUNTIME_SKILLS_ROOT", path),
            // The default is `skills` in the working directory.
            None => program.env_remove("AGENT_RUNTIME_SKILLS_ROOT"),
        };
        let status = status(program);
        assert!(status.contains(r#""ok":true"#), "{status}");
    }
}
