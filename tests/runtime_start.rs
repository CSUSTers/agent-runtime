//! Starts the real program with configurations that it should refuse or explain.
#![cfg(target_os = "linux")]

use std::{
    io::{Read as _, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn unshare_works() -> bool {
    let works = Command::new("unshare")
        .args(["--user", "--map-root-user", "true"])
        .output()
        .is_ok_and(|output| output.status.success());
    if !works {
        assert!(
            std::env::var_os("AGENT_RUNTIME_TEST_REQUIRE_NAMESPACE").is_none(),
            "unshare does not work"
        );
        let _ = writeln!(std::io::stderr(), "SKIP: unshare does not work");
    }
    works
}

fn runtime(program: &mut Command, directory: &Path) -> SocketAddr {
    let addr = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    program
        .current_dir(directory)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("AGENT_RUNTIME_ADDR", addr.to_string())
        .env("AGENT_RUNTIME_TOKEN", "token")
        .env("AGENT_RUNTIME_WORKSPACE_MAX_BYTES", "1000000")
        .env("AGENT_RUNTIME_SKILLS_ROOT", "")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    addr
}

/// The answer of `/v1/status`, after which the program is stopped.
fn status(mut program: Command, addr: SocketAddr) -> String {
    let mut child = program.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut response = String::new();
    while response.is_empty() && Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(addr) {
            let request = "GET /v1/status HTTP/1.1\r\nhost: test\r\nauthorization: Bearer token\r\nconnection: close\r\n\r\n";
            stream.write_all(request.as_bytes()).unwrap();
            stream.read_to_string(&mut response).unwrap();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    response
}

#[test]
fn root_must_be_allowed() {
    if !unshare_works() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let as_root = || {
        let mut program = Command::new("unshare");
        program
            .args(["--user", "--map-root-user"])
            .arg(env!("CARGO_BIN_EXE_agent-runtime"));
        let addr = runtime(&mut program, directory.path());
        program.env("AGENT_RUNTIME_BASH_ENABLED", "false");
        (program, addr)
    };

    let output = as_root().0.output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("AGENT_RUNTIME_ALLOW_ROOT"), "{stderr}");

    let (mut program, addr) = as_root();
    program.env("AGENT_RUNTIME_ALLOW_ROOT", "true");
    let status = status(program, addr);
    assert!(status.contains(r#""ok":true"#), "{status}");
}

#[test]
fn missing_namespaces_are_no_reason_to_use_proot_by_default() {
    if !unshare_works() {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    // A user namespace in which no more of them can be created.
    let script = "echo 0 > /proc/sys/user/max_user_namespaces && exec \"$0\"";
    let mut program = Command::new("unshare");
    program
        .args(["--user", "--map-root-user", "sh", "-c", script])
        .arg(env!("CARGO_BIN_EXE_agent-runtime"));
    let addr = runtime(&mut program, directory.path());
    program
        .env("AGENT_RUNTIME_ALLOW_ROOT", "true")
        .env("AGENT_RUNTIME_CGROUP_MODE", "delegated");

    let status = status(program, addr);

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
        let addr = runtime(&mut program, directory.path());
        program.env("AGENT_RUNTIME_BASH_ENABLED", "false");
        match skills_root {
            Some(path) => program.env("AGENT_RUNTIME_SKILLS_ROOT", path),
            // The default is `skills` in the working directory.
            None => program.env_remove("AGENT_RUNTIME_SKILLS_ROOT"),
        };
        let status = status(program, addr);
        assert!(status.contains(r#""ok":true"#), "{status}");
    }
}
