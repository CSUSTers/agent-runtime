use super::{
    BashHealth, CommandHandle, CommandOptions, CommandOutput, CommandSupervisor, ExecInitStage,
    ExecStatusRecord, ExecTarget, SupervisorError, Termination,
    supervisor::{
        DirectExecStatus,
        test_support::{fixture_cgroups, test_identity},
    },
};
use crate::{
    cgroup::CgroupManager,
    runtime_fetch_proxy::{CommandLaunch, CommandLifecycleLease, RuntimeFetchProxy},
};
use std::{
    cell::RefCell,
    io,
    path::PathBuf,
    sync::{Arc, Mutex, Once},
    time::Duration,
};

/// A supervisor whose commands get a cgroup made of ordinary files. The commands do not join
/// it, but reading its CPU usage and removing it use the same code as a real one.
struct Fixture {
    cgroups: CgroupManager,
    supervisor: CommandSupervisor,
    health: BashHealth,
    root: tempfile::TempDir,
    /// Files that the commands write.
    outside: tempfile::TempDir,
}

impl Fixture {
    fn new(cpu_budget: Duration) -> Self {
        let root = tempfile::tempdir().unwrap();
        let cgroups = fixture_cgroups(root.path());
        let supervisor = CommandSupervisor::test_direct_with_cgroups(cgroups.clone(), cpu_budget);
        Self {
            cgroups,
            health: supervisor.health(),
            supervisor,
            root,
            outside: tempfile::tempdir().unwrap(),
        }
    }

    fn cgroup(&self) -> PathBuf {
        self.root.path().join(test_identity().cgroup_name())
    }

    async fn start(&self, command: &str) -> CommandHandle {
        self.supervisor
            .start(bash(command), Vec::new(), Duration::from_secs(5))
            .await
            .unwrap()
    }

    fn write(&self, file: &str, content: &str) {
        std::fs::write(self.cgroup().join(file), content).unwrap();
    }

    /// Pretends that processes in the cgroup survive, or that they are gone.
    fn set_populated(&self, populated: bool) {
        self.write(
            "cgroup.events",
            &format!("populated {}\n", u8::from(populated)),
        );
    }

    fn leftovers(&self) -> usize {
        self.supervisor.inner.leftovers.len()
    }
}

fn bash(command: &str) -> ExecTarget {
    ExecTarget {
        program: "bash".into(),
        args: vec!["-c".into(), command.into()],
        cwd: "/".into(),
    }
}

thread_local! {
    static LOGS: RefCell<Logs> = RefCell::default();
}

#[derive(Clone, Default)]
pub(super) struct Logs(Arc<Mutex<Vec<u8>>>);

impl io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// Collects the log of this thread, which also runs the tasks of a `#[tokio::test]`.
    ///
    /// The subscriber is the one of the whole process. When a test sets one only for its own thread,
    /// and another thread is the first to reach an event, the event is disabled for both.
    pub(super) fn capture() -> Self {
        static SUBSCRIBER: Once = Once::new();

        SUBSCRIBER.call_once(|| {
            tracing_subscriber::fmt()
                .json()
                .with_writer(|| LOGS.with_borrow(Self::clone))
                .init();
        });
        let logs = Self::default();
        LOGS.set(logs.clone());
        logs
    }

    fn lines(&self) -> Vec<serde_json::Value> {
        serde_json::Deserializer::from_slice(&self.0.lock().unwrap())
            .into_iter()
            .map(Result::unwrap)
            .collect()
    }

    /// Fields of the lifecycle markers of the test command, in the order they were logged.
    fn markers(&self) -> Vec<serde_json::Value> {
        self.lines()
            .into_iter()
            .filter(|line| line["level"] == "INFO")
            .map(|mut line| line["fields"].take())
            .filter(|fields| fields["command_cgroup"] == test_identity().cgroup_name())
            .collect()
    }

    pub(super) fn errors(&self) -> Vec<serde_json::Value> {
        self.lines()
            .into_iter()
            .filter(|line| line["level"] == "ERROR")
            .map(|mut line| line["fields"].take())
            .collect()
    }

    fn contains(&self, message: &str) -> bool {
        String::from_utf8_lossy(&self.0.lock().unwrap()).contains(message)
    }
}

#[tokio::test]
async fn lifecycle_markers_are_logged_in_order_and_only_for_completed_steps() {
    let logs = Logs::capture();
    let fixture = Fixture::new(Duration::MAX);
    fixture.start("exit 0").await.wait().await.unwrap();

    let markers = logs.markers();
    assert_eq!(markers.len(), 2, "{markers:?}");
    assert_eq!(
        markers[0]["message"],
        "command_binding_owned_drain_complete"
    );
    for field in [
        "control_reader_outcome",
        "spawned_sessions",
        "joined_sessions",
        "joinset_empty",
        "job_channel_closed",
    ] {
        assert!(!markers[0][field].is_null(), "{field}");
    }
    assert_eq!(markers[1]["message"], "command_cgroup_cleanup_complete");
    assert!(!fixture.cgroup().exists());
}

#[tokio::test]
async fn surviving_processes_make_bash_unavailable_and_are_tried_again() {
    let logs = Logs::capture();
    let fixture = Fixture::new(Duration::MAX);
    let handle = fixture.start("exit 0").await;
    fixture.set_populated(true);

    let error = handle.wait().await.unwrap_err();

    assert!(matches!(error, SupervisorError::Cleanup(_)), "{error}");
    assert!(!fixture.health.is_ready());
    let errors = logs.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["category"], "cleanup");
    assert!(
        errors[0]["detail"].as_str().unwrap().contains("timed out"),
        "{errors:?}"
    );
    let markers = logs.markers();
    assert_eq!(markers.len(), 1, "{markers:?}");
    assert!(fixture.supervisor.recover_stale().await.is_err());
    assert_eq!(fixture.leftovers(), 1);

    fixture.set_populated(false);
    fixture.supervisor.recover_stale().await.unwrap();
    assert_eq!(fixture.leftovers(), 0);
    assert!(!fixture.cgroup().exists());
}

#[tokio::test]
async fn command_ends_with_its_processes_and_all_of_their_output() {
    let fixture = Fixture::new(Duration::MAX);
    let directory = fixture.outside.path();
    let handle = fixture
        .start(&format!(
            "cd {}; echo $$ > pid; until test -e go; do sleep 0.01; done; seq 10000",
            directory.display()
        ))
        .await;
    // The pipe stays open, because this process has it as well.
    let _pipe = loop {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let pid = std::fs::read_to_string(directory.join("pid")).unwrap_or_default();
        if let Some(pid) = pid.strip_suffix('\n') {
            let stdout = format!("/proc/{pid}/fd/1");
            break std::fs::File::options().write(true).open(stdout).unwrap();
        }
    };
    std::fs::write(directory.join("go"), "").unwrap();

    let output = tokio::time::timeout(Duration::from_secs(5), handle.wait())
        .await
        .expect("nothing of the command is left")
        .unwrap();

    assert_eq!(output.termination, Termination::Exited(0));
    assert!(output.stdout.ends_with("\n9999\n10000\n"), "{output:?}");
    assert!(!fixture.cgroup().exists());
}

#[tokio::test]
async fn used_up_cpu_budget_ends_the_command() {
    let fixture = Fixture::new(Duration::from_secs(1));
    let handle = fixture.start("sleep 5").await;
    fixture.write("cpu.stat", "usage_usec 1000000\n");

    let output = handle.wait().await.unwrap();

    assert_eq!(output.termination, Termination::CpuBudget);
    assert!(!fixture.cgroup().exists());
}

#[tokio::test]
async fn killed_command_ran_out_of_memory_if_the_cgroup_says_so() {
    for (events, expected, warned) in [
        ("oom 0\noom_kill 3\n", Termination::OutOfMemory, false),
        ("oom 3\noom_kill 0\n", Termination::Signal(9), false),
        ("", Termination::Signal(9), true),
    ] {
        let logs = Logs::capture();
        let fixture = Fixture::new(Duration::MAX);
        let handle = fixture
            .start("echo before; read -t 0.2 <> <(:); kill -9 $$")
            .await;
        fixture.write("memory.events", events);

        let output = handle.wait().await.unwrap();

        assert_eq!(output.termination, expected);
        assert_eq!(output.termination.exit_code(), -1);
        assert_eq!(output.stdout, "before\n");
        assert!(fixture.health.is_ready());
        assert_eq!(logs.contains("ran out of memory"), warned);
    }
}

#[tokio::test]
async fn unreadable_cpu_usage_ends_only_this_command() {
    let fixture = Fixture::new(Duration::MAX);
    let handle = fixture.start("sleep 5").await;
    fixture.write("cpu.stat", "invalid");
    let error = handle.wait().await.unwrap_err();

    assert!(error.to_string().contains("CPU usage"), "{error}");
    assert!(fixture.health.is_ready());
    assert!(!fixture.cgroup().exists());
}

/// Runs a command until its timeout and returns what the request got.
async fn time_out_with(
    fixture: &Fixture,
    lifecycle: CommandLifecycleLease,
    directory: PathBuf,
) -> CommandOutput {
    let command = format!(
        "echo $$ > {0}/pid; while :; do date > {0}/tick; sleep 0.05; done",
        fixture.outside.path().display()
    );
    let handle = fixture
        .supervisor
        .start_command_with_launch(
            test_identity(),
            bash(&command),
            move || {
                CommandLaunch::with_lifecycle_for_tests(Vec::new(), lifecycle)
                    .map_err(|error| error.to_string())
            },
            CommandOptions::new(Duration::from_millis(500), 1024),
            Some(directory),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle.wait())
        .await
        .expect("the request must return although the fetch sessions are stuck")
        .unwrap()
}

#[tokio::test]
async fn timed_out_command_is_killed_and_cleaned_up_whatever_fetch_does() {
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let (proxy, stuck) =
        RuntimeFetchProxy::with_test_binding_for_tests(async { Ok(()) }, async move {
            let _ = released.await;
            Ok((0, 0))
        });
    for (lifecycle, drained) in [
        (
            CommandLifecycleLease::with_test_tasks(async { Ok(()) }, async { Ok((1, 1)) }),
            true,
        ),
        (
            CommandLifecycleLease::with_test_tasks(async { Ok(()) }, async { Ok((2, 1)) }),
            false,
        ),
        (
            CommandLifecycleLease::with_test_tasks(async { Ok(()) }, async {
                Err("a fetch session panicked")
            }),
            false,
        ),
        (stuck, false),
    ] {
        let logs = Logs::capture();
        let fixture = Fixture::new(Duration::MAX);
        let directory = tempfile::tempdir().unwrap().keep();

        let output = time_out_with(&fixture, lifecycle, directory.clone()).await;

        assert_eq!(output.termination, Termination::Timeout);
        let pid = std::fs::read_to_string(fixture.outside.path().join("pid")).unwrap();
        assert!(!PathBuf::from(format!("/proc/{}", pid.trim())).exists());
        assert!(!directory.exists());
        assert!(!fixture.cgroup().exists());
        assert_eq!(fixture.cgroups.fixture_kill_log(), [fixture.cgroup()]);
        assert!(fixture.health.is_ready());
        assert_eq!(fixture.health.active_command_count(), 0);
        assert_eq!(fixture.leftovers(), 0);
        assert_eq!(logs.contains("did not end properly"), !drained);

        let output = fixture.start("echo next").await.wait().await.unwrap();
        assert_eq!(output.stdout, "next\n");
    }
    // Stuck sessions are waited for once more when the runtime exits.
    assert!(proxy.shutdown().await.is_err());
    release.send(()).unwrap();
    proxy.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_start_cleans_up_whatever_fetch_does() {
    let fixture = Fixture::new(Duration::MAX);
    let directory = tempfile::tempdir().unwrap().keep();
    let lifecycle = CommandLifecycleLease::with_test_tasks(async { Ok(()) }, async { Ok((2, 1)) });
    let result = fixture
        .supervisor
        .start_command_with_launch(
            test_identity(),
            ExecTarget {
                program: "/nonexistent".into(),
                args: Vec::new(),
                cwd: "/".into(),
            },
            move || {
                CommandLaunch::with_lifecycle_for_tests(Vec::new(), lifecycle)
                    .map_err(|error| error.to_string())
            },
            CommandOptions::new(Duration::from_secs(5), 1024),
            Some(directory.clone()),
        )
        .await;

    assert!(result.is_err());
    assert!(!directory.exists());
    assert!(!fixture.cgroup().exists());
    assert_eq!(fixture.leftovers(), 0);
    assert!(fixture.health.is_ready());
}

#[tokio::test]
async fn directory_that_cannot_be_removed_is_tried_again() {
    let fixture = Fixture::new(Duration::MAX);
    let parent = tempfile::tempdir().unwrap();
    let directory = parent.path().join("jail");
    std::fs::create_dir(&directory).unwrap();
    let writable = |writable: bool| {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = if writable { 0o700 } else { 0o500 };
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(mode)).unwrap();
    };
    writable(false);

    let output = fixture
        .supervisor
        .start_command(
            test_identity(),
            bash("echo done"),
            Vec::new(),
            Duration::from_secs(5),
            1024,
            Some(directory.clone()),
        )
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();

    assert_eq!(output.stdout, "done\n");
    assert!(fixture.health.is_ready());
    assert_eq!(fixture.leftovers(), 1);
    writable(true);
    fixture.supervisor.recover_stale().await.unwrap();
    assert_eq!(fixture.leftovers(), 0);
    assert!(!directory.exists());
}

#[tokio::test]
async fn failed_isolation_is_logged_once_with_stage_and_system_error() {
    let logs = Logs::capture();
    let record = ExecStatusRecord {
        stage: ExecInitStage::MountRoot,
        errno: 13,
    };
    let supervisor = CommandSupervisor::test_direct_with_exec_status(DirectExecStatus::Payload(
        record.encode().to_vec(),
    ));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let handle = supervisor.start(bash("exit 1"), Vec::new(), Duration::from_secs(5));
        handles.push(handle.await.unwrap());
    }
    for handle in handles {
        let error = handle.wait().await.unwrap_err().to_string();
        assert!(error.contains("MountRoot: Permission denied"), "{error}");
    }

    let errors = logs.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["category"], "enforcement");
    let detail = errors[0]["detail"].as_str().unwrap();
    assert!(
        detail.contains("MountRoot: Permission denied"),
        "{errors:?}"
    );
}

#[tokio::test]
async fn shutdown_is_not_logged_as_a_failure() {
    let logs = Logs::capture();
    let fixture = Fixture::new(Duration::MAX);
    fixture.start("exit 0").await.wait().await.unwrap();
    fixture.supervisor.shutdown().await;
    fixture.supervisor.recover_stale().await.unwrap();

    assert!(!fixture.health.is_ready());
    assert!(logs.errors().is_empty());
}
