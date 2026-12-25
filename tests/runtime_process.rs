//! Starts the real program, because these cases need a process that is killed or stopped.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::{Read as _, Write as _},
    net::{Shutdown, TcpStream},
    os::unix::fs::{PermissionsExt as _, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

const LIMIT: Duration = Duration::from_secs(20);
const TOKEN: &str = "token";

struct Runtime {
    process: Child,
    port: u16,
    log: PathBuf,
}

impl Runtime {
    /// The cgroup configuration is invalid, so bash is not available and only the file endpoints
    /// work.
    fn start(root: &Path, files: &Path, idle_timeout: &str) -> Self {
        Self::start_with(
            root,
            files,
            &[("AGENT_RUNTIME_TRANSFER_IDLE_TIMEOUT_SECS", idle_timeout)],
        )
    }

    fn start_with(root: &Path, files: &Path, environment: &[(&str, &str)]) -> Self {
        let log = tempfile::NamedTempFile::new_in(files)
            .unwrap()
            .into_temp_path()
            .keep()
            .unwrap();
        let skills = files.join("skills");
        fs::create_dir_all(&skills).unwrap();
        let process = Command::new(env!("CARGO_BIN_EXE_agent-runtime"))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("AGENT_RUNTIME_ADDR", "127.0.0.1:0")
            .env("AGENT_RUNTIME_TOKEN", TOKEN)
            .env("AGENT_RUNTIME_WORKSPACE_ROOT", root)
            .env("AGENT_RUNTIME_SKILLS_ROOT", skills)
            .env("AGENT_RUNTIME_WORKSPACE_MAX_BYTES", "1000000000")
            .env("AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT", "/missing")
            .env("AGENT_RUNTIME_CGROUP_ROOT", "/missing/commands")
            .env("AGENT_RUNTIME_TRACE_JSONL", files.join("trace.jsonl"))
            .envs(environment.iter().copied())
            .stdout(fs::File::create(&log).unwrap())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut runtime = Self {
            process,
            port: 0,
            log,
        };
        wait_until("the runtime starts", || {
            assert!(runtime.process.try_wait().unwrap().is_none());
            runtime.port = runtime
                .log()
                .split_once("\"addr\":\"127.0.0.1:")
                .and_then(|(_, rest)| rest.split_once('"'))
                .map_or(0, |(port, _)| port.parse().unwrap());
            runtime.port != 0
        });
        runtime
    }

    fn send(&self, path: &str, content_length: usize, body: &[u8]) -> TcpStream {
        self.send_with_token(TOKEN, path, content_length, body)
    }

    fn send_with_token(
        &self,
        token: &str,
        path: &str,
        content_length: usize,
        body: &[u8],
    ) -> TcpStream {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: runtime\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/json\r\nContent-Length: {content_length}\r\n\
             Connection: close\r\n\r\n"
        )
        .unwrap();
        stream.write_all(body).unwrap();
        stream
    }

    /// Returns the whole response.
    fn call(&self, path: &str, body: &[u8]) -> String {
        let mut response = Vec::new();
        self.send(path, body.len(), body)
            .read_to_end(&mut response)
            .unwrap();
        String::from_utf8_lossy(&response).into_owned()
    }

    fn reset(&self) -> String {
        self.call("/v1/reset", br#"{"namespace":"ns","run_id":"run"}"#)
    }

    fn stalled_upload(&self, workspace_root: &Path) -> TcpStream {
        let stream = self.send(
            "/v1/write_bytes?namespace=ns&run_id=run&path=upload",
            1_000_000,
            &[0; 1000],
        );
        wait_until("the upload has started", || {
            files_below(workspace_root)
                .iter()
                .any(|file| fs::metadata(file).is_ok_and(|metadata| metadata.len() == 1000))
        });
        stream
    }

    fn terminate(&mut self) {
        let pid = i32::try_from(self.process.id()).unwrap();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        wait_until("the runtime stops", || {
            self.process.try_wait().unwrap().is_some()
        });
        assert!(self.process.wait().unwrap().success());
    }

    fn kill(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < LIMIT, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Without the metadata of the workspaces, unless `root` is their directory.
fn files_below(root: &Path) -> Vec<PathBuf> {
    let mut files = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".runtime-meta")
        .flatten()
        .filter(|entry| !entry.file_type().is_dir())
        .map(|entry| entry.path().to_path_buf())
        .collect::<Vec<_>>();
    files.sort();
    files
}

#[test]
fn start_removes_what_a_killed_runtime_left_behind() {
    let (root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = root.path();
    let mut killed = Runtime::start(root, files.path(), "60");
    let content = br#"{"namespace":"ns","run_id":"run","path":"kept","content":"text"}"#;
    assert!(killed.call("/v1/write", content).contains("200 OK"));
    let _upload = killed.stalled_upload(root);
    killed.kill();
    let mut left = files_below(root);
    assert_eq!(left.len(), 2, "{left:?}");

    // What a command leaves behind.
    let outside = files.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let reserved = ".x.agent-runtime-0123456789abcdef.tmp";
    fs::write(outside.join(reserved), "outside").unwrap();
    let jail = root.join(".runtime-jails/ns/0123/tmp");
    let locked = jail.join("locked");
    fs::create_dir_all(&locked).unwrap();
    fs::set_permissions(
        root.join(".runtime-jails"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    fs::write(jail.join("scratch"), [0; 5000]).unwrap();
    // Removed as well, but not counted.
    fs::write(locked.join("file"), "locked").unwrap();
    symlink(&outside, jail.join("link")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let workspace = left[0].parent().unwrap().to_path_buf();
    fs::create_dir_all(workspace.join("a/b")).unwrap();
    fs::write(workspace.join("a/b").join(reserved), [0; 20]).unwrap();
    symlink(&outside, workspace.join("a/link")).unwrap();
    symlink(
        "kept",
        workspace.join(".l.agent-runtime-0123456789abcdef.tmp"),
    )
    .unwrap();
    for similar in [
        "a.tmp",
        ".agent-runtime-0123456789abcdef.tmp",
        ".x.agent-runtime-0123456789abcde.tmp",
        ".x.agent-runtime-0123456789ABCDEF.tmp",
        ".x.agent-runtime-0123456789abcdef.tmp.bak",
        "x.agent-runtime-0123456789abcdef.tmp",
    ] {
        fs::write(workspace.join(similar), "similar").unwrap();
    }
    let expected = {
        let mut files = files_below(&workspace);
        files.retain(|file| {
            !file.ends_with(reserved)
                && !file
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with(".upload.")
        });
        files
    };
    left.clear();

    let started = Runtime::start(root, files.path(), "60");
    assert_eq!(files_below(root), expected);
    assert_eq!(
        fs::read_dir(root.join(".runtime-jails")).unwrap().count(),
        0
    );
    assert_eq!(fs::read(outside.join(reserved)).unwrap(), b"outside");
    let log = started.log();
    for expected in [
        "\"command_files\":1,\"command_bytes\":5000",
        "\"upload_files\":2,\"upload_bytes\":1020",
    ] {
        assert!(log.contains(expected), "{log}");
    }
    assert!(started.call("/v1/write", content).contains("200 OK"));
}

#[test]
fn log_tells_which_directories_cannot_be_measured_and_why() {
    let (root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let locked = ["other", "workspace/a/locked", "lost+found"].map(|path| root.path().join(path));
    for path in &locked {
        fs::create_dir_all(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
    }
    let runtime = Runtime::start(root.path(), files.path(), "60");
    for path in &locked {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let log = runtime.log();
    for path in &locked[..2] {
        let warning = log
            .lines()
            .find(|line| line.contains(path.to_str().unwrap()))
            .unwrap_or_else(|| panic!("{log}"));
        assert!(warning.contains("Permission denied"), "{warning}");
    }
    // A new ext4 file system has this directory, and only root can read it.
    assert!(!log.contains("lost+found"), "{log}");
}

#[test]
fn second_runtime_does_not_touch_the_files_of_the_first() {
    let (root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = root.path();
    let first = Runtime::start(root, files.path(), "60");
    let jail = root.join(".runtime-jails/ns/0123");
    fs::create_dir_all(&jail).unwrap();
    fs::write(jail.join("scratch"), "in use").unwrap();
    let mut upload = first.stalled_upload(root);

    let second = Runtime::start(root, files.path(), "60");
    assert!(second.log().contains("another runtime"), "{}", second.log());
    assert_eq!(fs::read(jail.join("scratch")).unwrap(), b"in use");
    upload.write_all(&[0; 999_000]).unwrap();
    let mut response = String::new();
    upload.read_to_string(&mut response).unwrap();
    assert!(response.contains("200 OK"), "{response}");
}

#[test]
fn second_runtime_takes_over_when_the_first_has_ended() {
    let (root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = root.path();
    let mut first = Runtime::start(root, files.path(), "60");
    let content = br#"{"namespace":"ns","run_id":"run","path":"file","content":"text"}"#;
    assert!(first.call("/v1/write", content).contains("200 OK"));
    let unused = files_below(&root.join(".runtime-meta")).remove(0);
    fs::File::open(&unused)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(1000))
        .unwrap();

    let ttl = [("AGENT_RUNTIME_WORKSPACE_TTL_SECS", "600")];
    let second = Runtime::start_with(root, files.path(), &ttl);
    assert!(second.log().contains("another runtime"));
    assert!(unused.exists());
    first.terminate();
    wait_until("the unused workspace is deleted", || !unused.exists());
    let mut third = Runtime::start(root, files.path(), "60");
    assert!(third.log().contains("another runtime"));
    third.terminate();
}

#[test]
fn stop_does_not_wait_for_a_stalled_upload() {
    let (root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut runtime = Runtime::start(root.path(), files.path(), "60");
    let _upload = runtime.stalled_upload(root.path());
    let start = Instant::now();
    runtime.terminate();
    assert!(start.elapsed() < Duration::from_secs(9));
    assert!(files_below(root.path()).is_empty());
}

#[test]
fn stop_does_not_wait_for_a_stalled_export() {
    let (root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let environment = [("AGENT_RUNTIME_ADMIN_TOKEN", "admin")];
    let mut runtime = Runtime::start_with(root.path(), files.path(), &environment);
    let content = br#"{"namespace":"ns","run_id":"run","path":"file","content":"text"}"#;
    assert!(runtime.call("/v1/write", content).contains("200 OK"));
    // Sparse, and more than the buffers of the connection can hold.
    fs::File::options()
        .write(true)
        .open(&files_below(root.path())[0])
        .unwrap()
        .set_len(50_000_000)
        .unwrap();
    let body = br#"{"namespace":"ns"}"#;
    let mut export = runtime.send_with_token("admin", "/v1/workspaces/export", body.len(), body);
    let mut start_of_response = [0; 1000];
    export.read_exact(&mut start_of_response).unwrap();
    assert!(start_of_response.starts_with(b"HTTP/1.1 200 OK"));
    let start = Instant::now();
    runtime.terminate();
    assert!(start.elapsed() < Duration::from_secs(9));
}

#[test]
fn stop_waits_for_a_reset_without_a_client() {
    let (root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut runtime = Runtime::start(root.path(), files.path(), "60");
    let content = br#"{"namespace":"ns","run_id":"run","path":"file","content":"text"}"#;
    assert!(runtime.call("/v1/write", content).contains("200 OK"));
    let workspace = files_below(root.path())[0].parent().unwrap().to_path_buf();
    for directory in 0..100 {
        let directory = workspace.join(directory.to_string());
        fs::create_dir(&directory).unwrap();
        for file in 0..200 {
            fs::File::create(directory.join(file.to_string())).unwrap();
        }
    }
    let body = br#"{"namespace":"ns","run_id":"run"}"#;
    let reset = runtime.send("/v1/reset", body.len(), body);
    let count = || fs::read_dir(&workspace).map_or(0, Iterator::count);
    let before = count();
    wait_until("the reset has started", || count() < before);
    reset.shutdown(Shutdown::Both).unwrap();
    drop(reset);
    runtime.terminate();
    assert!(!workspace.exists());
    let trace = fs::read_to_string(files.path().join("trace.jsonl")).unwrap();
    assert!(trace.contains("\"op\":\"reset\""), "{trace}");
}

#[test]
fn download_ends_when_the_client_stops_reading() {
    let (root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let runtime = Runtime::start(root.path(), files.path(), "1");
    let content = br#"{"namespace":"ns","run_id":"run","path":"file","content":"text"}"#;
    assert!(runtime.call("/v1/write", content).contains("200 OK"));
    // Sparse, and more than the buffers of the connection can hold.
    let file = files_below(root.path()).remove(0);
    fs::File::options()
        .write(true)
        .open(file)
        .unwrap()
        .set_len(50_000_000)
        .unwrap();
    let body = br#"{"namespace":"ns","run_id":"run","path":"file"}"#;
    let mut download = runtime.send("/v1/read_bytes", body.len(), body);
    download.read_exact(&mut [0; 1000]).unwrap();
    assert!(runtime.reset().contains("namespace_active"));
    wait_until("the download is aborted", || {
        runtime.reset().contains("200 OK")
    });
}

#[test]
fn unused_workspaces_are_deleted_when_this_is_configured() {
    let (root, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let root = root.path();
    let mut runtime = Runtime::start(root, files.path(), "60");
    for namespace in ["old", "recent"] {
        let content =
            format!(r#"{{"namespace":"{namespace}","run_id":"run","path":"a","content":"text"}}"#);
        let response = runtime.call("/v1/write", content.as_bytes());
        assert!(response.contains("200 OK"), "{response}");
    }
    runtime.terminate();
    let metadata = files_below(&root.join(".runtime-meta"));
    assert_eq!(metadata.len(), 2);
    let old = metadata
        .iter()
        .find(|path| fs::read_to_string(path).unwrap().contains("\"old\""))
        .unwrap();
    fs::File::open(old)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(1000))
        .unwrap();
    // The name of a workspace that somebody deleted meanwhile.
    let missing = root.join(format!(".runtime-meta/{}.json", "0".repeat(64)));
    fs::write(&missing, "{}").unwrap();

    let mut runtime = Runtime::start(root, files.path(), "60");
    assert!(!missing.exists());
    assert!(old.exists());
    runtime.terminate();

    let workspace = root.join(old.file_stem().unwrap());
    assert!(workspace.exists());
    let ttl = [("AGENT_RUNTIME_WORKSPACE_TTL_SECS", "600")];
    let _runtime = Runtime::start_with(root, files.path(), &ttl);
    wait_until("the workspace is deleted", || !old.exists());
    assert!(!workspace.exists());
    assert_eq!(files_below(root).len(), 1);
}
