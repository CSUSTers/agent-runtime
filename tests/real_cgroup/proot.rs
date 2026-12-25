//! Commands in proot, started like in production. The unit tests start them without Landlock.
use super::{cgroup_root, post, runtime_state, supervisor};
use crate::sandbox::{proot_available, skip};
use agent_runtime::{BashSandboxMode, sandbox::landlock};
use serde_json::json;
use std::{fs, path::Path};

#[tokio::test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
async fn commands_in_proot_change_only_their_own_files() {
    if !proot_available() {
        return;
    }
    let workspace = tempfile::tempdir().unwrap();
    // Not in /tmp, which proot needs for itself.
    let skills = tempfile::tempdir_in("/dev/shm").unwrap();
    let skill = skills.path().join("one");
    fs::create_dir(&skill).unwrap();
    fs::write(skill.join("run.sh"), "echo original\n").unwrap();
    let supervisor = supervisor(
        &cgroup_root(),
        Path::new(env!("CARGO_BIN_EXE_agent-runtime-exec")).into(),
    );
    let mut state = runtime_state(workspace.path(), supervisor).await;
    state.bash_sandbox.effective = BashSandboxMode::Proot;
    state.skills_root = Some(skills.path().into());
    let app = agent_runtime::app(state);

    let command = "mkdir a b && echo text > a/file && mv a/file b/file && cat b/file \
        && echo temporary > /tmp/file && cat /tmp/file && ls /skills && bash /skills/one/run.sh";
    let output = post(&app, "/v1/bash", json!({ "command": command })).await;
    assert_eq!(
        output["stdout"], "text\ntemporary\none\noriginal\n",
        "{output}"
    );

    if landlock::probe_abi().is_err() {
        return skip("this kernel has no Landlock");
    }
    let command = "echo changed > /skills/one/run.sh; echo new > /skills/one/new; \
        rm -f /skills/one/run.sh; mv /skills/one /skills/two; true";
    let output = post(&app, "/v1/bash", json!({ "command": command })).await;
    assert_eq!(output["exit_code"], 0, "{output}");
    let script = fs::read_to_string(skill.join("run.sh")).unwrap();
    assert_eq!(script, "echo original\n", "{output}");
    assert!(!skill.join("new").exists(), "{output}");
}
