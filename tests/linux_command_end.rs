#![cfg(target_os = "linux")]

use agent_runtime::{
    config::LandlockPolicy,
    exec::{
        ExecSandboxSpec, ExecSpec, ExecStartupOutcome, NamespaceSandboxSpec, RlimitSpec,
        spawn_exec_helper,
    },
    sandbox::namespace::{ensure_anchored_jail_dir, probe_sandbox},
};
use std::{fs, io::Write as _, path::Path, time::Duration};
use tokio::io::AsyncReadExt as _;

const HELPER: &str = env!("CARGO_BIN_EXE_agent-runtime-exec");

/// The monitor is the child of the runtime and dies with it.
#[tokio::test]
async fn command_ends_with_its_monitor() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let probe = probe_sandbox(root, Path::new(HELPER), LandlockPolicy::Auto).await;
    if let Some(reason) = probe.namespace_error.as_deref()
        && reason.starts_with("NamespaceEnter: unshare:")
        && std::env::var_os("AGENT_RUNTIME_TEST_REQUIRE_NAMESPACE").is_none()
    {
        // Unlike eprintln!, this is visible without --nocapture.
        let _ = writeln!(
            std::io::stderr(),
            "SKIP: unprivileged namespaces unavailable: {reason}"
        );
        return;
    }
    assert!(probe.namespace_ok, "{:?}", probe.namespace_error);
    fs::create_dir(root.join("workspace")).unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();
    ensure_anchored_jail_dir(root, "workspace", "command").unwrap();
    let spec = ExecSpec {
        sandbox: ExecSandboxSpec::Namespace(NamespaceSandboxSpec {
            workspace_root_host: root.into(),
            namespace_storage_key: "workspace".into(),
            command_id: "command".into(),
            workspace_host: root.join("workspace"),
            skills_host: None,
            skills_dotenv_masks: vec![],
            readonly_paths: vec![],
            landlock: LandlockPolicy::Auto,
        }),
        cgroup_procs: root.join("cgroup.procs"),
        program: "/bin/bash".into(),
        args: vec!["-c".into(), "sleep 20 & echo started; wait".into()],
        cwd: "/workspace".into(),
        env: vec![("PATH".into(), "/bin:/usr/bin".into())],
        rlimits: RlimitSpec::approved_defaults(),
    };
    let mut spawned = spawn_exec_helper(Path::new(HELPER), &spec).unwrap();
    assert_eq!(
        spawned.wait_for_startup().await.unwrap(),
        ExecStartupOutcome::TargetExecSucceeded
    );
    let mut stdout = spawned.child.stdout.take().unwrap();
    let mut started = [0; 8];
    stdout.read_exact(&mut started).await.unwrap();
    assert_eq!(&started, b"started\n");

    spawned.child.kill().await.unwrap();
    // The pipe is closed when the last process of the command is gone.
    tokio::time::timeout(Duration::from_secs(5), stdout.read_to_end(&mut Vec::new()))
        .await
        .expect("the command is still running")
        .unwrap();
}
