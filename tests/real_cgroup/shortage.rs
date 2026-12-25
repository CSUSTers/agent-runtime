//! Commands while there are no processes or no descriptors left.
use super::{cgroup_root, post, runtime_state, supervisor, wait_until_gone};
use agent_runtime::{
    cgroup::CommandIdentity,
    exec::{ExecTarget, Termination},
};
use serde_json::json;
use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[tokio::test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
async fn used_up_processes_are_a_temporary_problem() {
    // Like the cgroup of all commands, but with room for one process.
    let parent = cgroup_root().join("few-processes");
    fs::create_dir(&parent).unwrap();
    fs::write(parent.join("cgroup.subtree_control"), "+cpu +memory +pids").unwrap();
    fs::write(parent.join("pids.max"), "1").unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let supervisor = supervisor(&parent, env!("CARGO_BIN_EXE_agent-runtime-exec").into());
    let state = runtime_state(workspace.path(), supervisor).await;
    let health = state.bash_health.clone();
    let app = agent_runtime::app(state);
    let command = json!({"command": "echo works"});

    let error = post(&app, "/v1/bash", command.clone()).await;
    assert_eq!(error["code"], "resources_exhausted", "{error}");
    assert!(health.is_ready(), "{}", health.reason());

    fs::write(parent.join("pids.max"), "max").unwrap();
    let output = post(&app, "/v1/bash", command).await;
    assert_eq!(output["stdout"], "works\n", "{output}");
    // This fails if a command has left something behind.
    fs::remove_dir(parent).unwrap();
}

#[tokio::test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
async fn command_ends_properly_while_all_descriptors_are_in_use() {
    let supervisor = supervisor(
        &cgroup_root(),
        env!("CARGO_BIN_EXE_agent-runtime-exec").into(),
    );
    let start = async |name: &str, command: &str| {
        let target = ExecTarget {
            program: "bash".into(),
            args: vec!["-c".into(), command.into()],
            cwd: "/".into(),
        };
        let identity = CommandIdentity::new("probe", "descriptors", name);
        let environment = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
        let timeout = Duration::from_secs(10);
        supervisor
            .start_command(identity, target, environment, timeout, 1024, None)
            .await
            .unwrap()
    };
    let command = start("first", "sleep 1000 & echo $!; sleep 0.5; exit 3").await;
    let ended = Arc::new(AtomicBool::new(false));
    // Also takes the descriptors that become free when the command ends.
    let user = std::thread::spawn({
        let ended = Arc::clone(&ended);
        move || {
            let mut files = Vec::new();
            let mut all_in_use = false;
            while !ended.load(Ordering::Relaxed) {
                match fs::File::open("/dev/null") {
                    Ok(file) => files.push(file),
                    Err(_) => {
                        all_in_use = true;
                        std::thread::sleep(Duration::from_micros(100));
                    }
                }
            }
            all_in_use
        }
    });

    let output = command.wait().await;
    ended.store(true, Ordering::Relaxed);
    assert!(user.join().unwrap());
    let output = output.unwrap();
    assert_eq!(output.termination, Termination::Exited(3));
    wait_until_gone(output.stdout.trim()).await;
    assert!(supervisor.health().is_ready());

    supervisor.recover_stale().await.unwrap();
    let next = start("next", "echo works").await.wait().await.unwrap();
    assert_eq!(next.stdout, "works\n");
}
