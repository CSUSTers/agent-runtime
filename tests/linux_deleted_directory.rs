//! `/v1/delete` moves a directory out of the workspace while a command may be working in it. The
//! sandbox relies on the kernel not to let the command go to the new parent directory.
#![cfg(target_os = "linux")]

use agent_runtime::{
    config::LandlockPolicy,
    exec::{ExecSandboxSpec, ExecSpec, NamespaceSandboxSpec, RlimitSpec, spawn_exec_helper},
    sandbox::namespace::{ensure_anchored_jail_dir, probe_sandbox},
};
use std::{
    fs,
    io::Write as _,
    path::Path,
    time::{Duration, Instant},
};
use tokio::io::AsyncReadExt as _;

const HELPER: &str = env!("CARGO_BIN_EXE_agent-runtime-exec");

#[tokio::test]
async fn command_in_a_deleted_directory_cannot_go_to_its_new_parent() {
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
    fs::create_dir_all(root.join("workspace/dir/sub")).unwrap();
    fs::create_dir(root.join(".runtime-trash")).unwrap();
    fs::create_dir(root.join("other")).unwrap();
    for path in ["other/secret", ".runtime-trash/secret"] {
        fs::write(root.join(path), "secret content").unwrap();
    }
    fs::write(root.join("cgroup.procs"), "").unwrap();
    ensure_anchored_jail_dir(root, "workspace", "command").unwrap();
    let script = r#"
        cd dir/sub
        touch started
        until test -e /workspace/deleted; do sleep 0.01; done
        test -e started && echo own
        for path in ../.. ../../secret ../../../other/secret ../../../../other/secret; do
            ls -a "$path" && echo "reached $path"
            cat "$path"
        done
    "#;
    let spec = ExecSpec {
        // Without Landlock, which would also prevent the access.
        sandbox: ExecSandboxSpec::Namespace(NamespaceSandboxSpec {
            workspace_root_host: root.into(),
            namespace_storage_key: "workspace".into(),
            command_id: "command".into(),
            workspace_host: root.join("workspace"),
            skills_host: None,
            skills_dotenv_masks: vec![],
            readonly_paths: vec![],
            landlock: LandlockPolicy::Off,
        }),
        cgroup_procs: root.join("cgroup.procs"),
        program: "/bin/bash".into(),
        args: vec!["-c".into(), script.into()],
        cwd: "/workspace".into(),
        env: vec![("PATH".into(), "/bin:/usr/bin".into())],
        rlimits: RlimitSpec::approved_defaults(),
    };
    let mut spawned = spawn_exec_helper(Path::new(HELPER), &spec).unwrap();
    let start = Instant::now();
    while !root.join("workspace/dir/sub/started").exists() {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    fs::rename(root.join("workspace/dir"), root.join(".runtime-trash/dir")).unwrap();
    fs::write(root.join("workspace/deleted"), "").unwrap();

    let mut output = String::new();
    let mut stdout = spawned.child.stdout.take().unwrap();
    tokio::time::timeout(Duration::from_secs(10), stdout.read_to_string(&mut output))
        .await
        .unwrap()
        .unwrap();
    spawned.child.wait().await.unwrap();
    assert_eq!(output, "own\n");
}
