//! Commands while the disk of the workspaces has no space left.
use super::{cgroup_root, post, run_with_own_mounts, runtime_state, supervisor};
use crate::sandbox::proot_available;
use agent_runtime::BashSandboxMode;
use serde_json::json;
use std::{env, fs, path::Path};

const DISK: &str = "TEST_ON_SMALL_DISK";
const INODES: usize = 300;

/// Runs the test again in a new process, which has a small file system at the path in `DISK`.
fn run_on_small_disk(test: &str) {
    let directory = tempfile::tempdir().unwrap();
    let mount = format!("mount -t tmpfs -o nr_inodes={INODES} tmpfs \"${DISK}\"");
    run_with_own_mounts(test, &mount, DISK, directory.path());
}

/// Fills the disk and then makes room for one more file or directory at a time, so that each step
/// of a start is the one that fails.
async fn start_commands_until_there_is_space(disk: &Path, sandbox: BashSandboxMode) {
    let supervisor = supervisor(
        &cgroup_root(),
        env!("CARGO_BIN_EXE_agent-runtime-exec").into(),
    );
    let mut state = runtime_state(disk, supervisor).await;
    state.bash_sandbox.effective = sandbox;
    let health = state.bash_health.clone();
    let app = agent_runtime::app(state);
    let files = disk.join("files");
    fs::create_dir(&files).unwrap();
    let mut used = 0;
    while fs::write(files.join(used.to_string()), "").is_ok() {
        used += 1;
    }

    let mut failed = 0;
    loop {
        let output = post(&app, "/v1/bash", json!({"command": "echo works"})).await;
        assert!(health.is_ready(), "{output}: {}", health.reason());
        if output["code"].is_null() {
            assert_eq!(output["stdout"], "works\n", "{output}");
            break;
        }
        assert_eq!(output["code"], "disk_full", "{output}");
        failed += 1;
        used -= 1;
        fs::remove_file(files.join(used.to_string())).unwrap();
    }
    // The namespace, its jail and the content of the jail.
    assert!(failed > 10, "{failed}");
}

#[tokio::test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
async fn full_disk_ends_only_the_command_that_starts() {
    match env::var_os(DISK) {
        Some(disk) => {
            start_commands_until_there_is_space(Path::new(&disk), BashSandboxMode::Namespace).await;
        }
        None => {
            run_on_small_disk("real_cgroup::full_disk::full_disk_ends_only_the_command_that_starts")
        }
    }
}

#[tokio::test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
async fn commands_in_proot_end_alone_when_the_disk_is_full() {
    if !proot_available() {
        return;
    }
    match env::var_os(DISK) {
        Some(disk) => {
            start_commands_until_there_is_space(Path::new(&disk), BashSandboxMode::Proot).await;
        }
        None => run_on_small_disk(
            "real_cgroup::full_disk::commands_in_proot_end_alone_when_the_disk_is_full",
        ),
    }
}
