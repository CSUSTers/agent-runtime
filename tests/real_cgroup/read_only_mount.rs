//! A container often has a writable mount only for the cgroup of the commands.
use super::{cgroup_root, post, run_with_own_mounts, runtime_state, supervisor};
use agent_runtime::cgroup::{CgroupMode, CgroupTopologyConfig, CommandLimits};
use serde_json::json;
use std::{env, fs, io};

const COMMANDS: &str = "TEST_WITH_READ_ONLY_CGROUPS";

#[tokio::test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
async fn only_the_cgroup_of_the_commands_needs_a_writable_mount() {
    let commands_root = cgroup_root();
    if env::var_os(COMMANDS).is_none() {
        let all = "/sys/fs/cgroup";
        let mounts = format!(
            "mount --bind {all} {all} && mount --bind \"${COMMANDS}\" \"${COMMANDS}\" && \
             mount -o remount,bind,ro,nosuid,nodev,noexec {all}"
        );
        return run_with_own_mounts(
            "real_cgroup::read_only_mount::only_the_cgroup_of_the_commands_needs_a_writable_mount",
            &mounts,
            COMMANDS,
            &commands_root,
        );
    }
    let aggregate_root = commands_root.parent().unwrap().to_path_buf();
    let procs = aggregate_root.join("cgroup.procs");
    let error = fs::OpenOptions::new().write(true).open(procs).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::ReadOnlyFilesystem);

    let mode = CgroupMode::External(CgroupTopologyConfig {
        aggregate_root,
        commands_root: commands_root.clone(),
    });
    mode.prepare(&CommandLimits::approved_defaults(), false, 0)
        .unwrap();

    let workspace = tempfile::tempdir().unwrap();
    let helper = env!("CARGO_BIN_EXE_agent-runtime-exec").into();
    let supervisor = supervisor(&commands_root, helper);
    let app = agent_runtime::app(runtime_state(workspace.path(), supervisor).await);
    let output = post(&app, "/v1/bash", json!({"command": "echo works"})).await;
    assert_eq!(output["stdout"], "works\n", "{output}");
}
