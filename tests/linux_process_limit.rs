//! The limit for processes counts for all commands together.
#![cfg(target_os = "linux")]

use agent_runtime::{
    config::LandlockPolicy,
    exec::{
        ExecSandboxSpec, ExecSpec, ExecStartupOutcome, NamespaceSandboxSpec, RlimitSpec,
        SpawnedExecHelper, spawn_exec_helper,
    },
    sandbox::namespace::ensure_anchored_jail_dir,
};
use std::{fs, io::Write as _, path::Path, process::Command, time::Duration};

const HELPER: &str = env!("CARGO_BIN_EXE_agent-runtime-exec");
const NESTED: &str = "TEST_IN_NEW_USER_NAMESPACE";
const PROCESSES: usize = 30;

/// Runs as a command in the sandbox.
#[test]
#[ignore = "started by the other test"]
fn start_processes() {
    let mut count = 0;
    while count < PROCESSES {
        match unsafe { libc::fork() } {
            -1 => break,
            0 => loop {
                unsafe { libc::pause() };
            },
            _ => count += 1,
        }
    }
    let name = std::env::var("NAME").unwrap();
    fs::write(format!("/workspace/{name}.tmp"), count.to_string()).unwrap();
    fs::rename(
        format!("/workspace/{name}.tmp"),
        format!("/workspace/{name}"),
    )
    .unwrap();
    while !Path::new("/workspace/stop").exists() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

async fn start_command(root: &Path, name: &str) -> (SpawnedExecHelper, usize) {
    ensure_anchored_jail_dir(root, "workspace", name).unwrap();
    let spec = ExecSpec {
        sandbox: ExecSandboxSpec::Namespace(NamespaceSandboxSpec {
            workspace_root_host: root.into(),
            namespace_storage_key: "workspace".into(),
            command_id: name.into(),
            workspace_host: root.join("workspace"),
            skills_host: None,
            skills_dotenv_masks: vec![],
            readonly_paths: vec![],
            landlock: LandlockPolicy::Auto,
        }),
        cgroup_procs: root.join("cgroup.procs"),
        program: "/workspace/program".into(),
        args: ["--exact", "start_processes", "--ignored"]
            .map(Into::into)
            .into(),
        cwd: "/workspace".into(),
        env: vec![("NAME".into(), name.into())],
        rlimits: RlimitSpec {
            nproc: 50,
            ..RlimitSpec::approved_defaults()
        },
    };
    let mut command = spawn_exec_helper(Path::new(HELPER), &spec).unwrap();
    assert_eq!(
        command.wait_for_startup().await.unwrap(),
        ExecStartupOutcome::TargetExecSucceeded
    );
    let count = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(count) = fs::read_to_string(root.join("workspace").join(name)) {
                break count.parse().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    (command, count)
}

#[tokio::test]
async fn process_limit_counts_for_all_commands_together() {
    if std::env::var_os(NESTED).is_none() {
        // The other processes of this user do not count in a new user namespace.
        let in_namespace = |program: &Path| {
            let mut command = Command::new("unshare");
            command.args(["--user", "--map-current-user"]).arg(program);
            command
        };
        let available = in_namespace(Path::new("true")).output();
        if !available.is_ok_and(|output| output.status.success()) {
            assert!(
                std::env::var_os("AGENT_RUNTIME_TEST_REQUIRE_NAMESPACE").is_none(),
                "unshare does not work"
            );
            let _ = writeln!(std::io::stderr(), "SKIP: unshare does not work");
            return;
        }
        let output = in_namespace(&std::env::current_exe().unwrap())
            .args(["--exact", "process_limit_counts_for_all_commands_together"])
            .env(NESTED, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    fs::create_dir(root.join("workspace")).unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();
    fs::copy(
        std::env::current_exe().unwrap(),
        root.join("workspace/program"),
    )
    .unwrap();

    let (first, first_count) = start_command(root, "first").await;
    let (second, second_count) = start_command(root, "second").await;
    fs::write(root.join("workspace/stop"), "").unwrap();
    for command in [first, second] {
        let output = command.child.wait_with_output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    assert_eq!(first_count, PROCESSES);
    assert!((1..PROCESSES).contains(&second_count), "{second_count}");
}
