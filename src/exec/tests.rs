use super::{
    CommandSupervisor, ExecSpec, ExecTarget, RlimitSpec, SupervisorError, Termination,
    supervisor::DirectExecStatus,
};
#[cfg(not(target_os = "linux"))]
use crate::cgroup::{CgroupConfig, CommandLimits};
use std::{path::PathBuf, time::Duration};

fn shell_target(command: &str) -> ExecTarget {
    if cfg!(windows) {
        ExecTarget {
            program: PathBuf::from("cmd"),
            args: vec!["/C".to_string(), command.to_string()],
            cwd: std::env::current_dir().unwrap(),
        }
    } else {
        ExecTarget {
            program: PathBuf::from("bash"),
            args: vec!["-lc".to_string(), command.to_string()],
            cwd: std::env::current_dir().unwrap(),
        }
    }
}

fn sleep_command() -> &'static str {
    if cfg!(windows) {
        "for /L %i in (1,1,2147483647) do @rem"
    } else {
        "sleep 2"
    }
}

#[test]
fn helper_environment_uses_final_environment_policy() {
    let to_config = |env| {
        ExecSpec {
            env,
            ..budget_spec()
        }
        .to_config()
    };
    to_config(vec![
        ("PATH".to_string(), "/bin".to_string()),
        ("HOME".to_string(), "/tmp".to_string()),
        ("AGENT_FETCH_CONTROL_FD".to_string(), "4".to_string()),
        (
            "AGENT_FETCH_REQUEST_BODY_MAX_BYTES".to_string(),
            "8388608".to_string(),
        ),
        ("APP_LITERAL".to_string(), "fixture-value".to_string()),
        ("HTTPS_PROXY".to_string(), "http://127.0.0.1:1".to_string()),
    ])
    .unwrap();
    for name in ["LD_PRELOAD", "BASH_ENV", "ENV", "PROOT_HIDDEN"] {
        let error = to_config(vec![(name.to_string(), "fixture-private".to_string())]).unwrap_err();
        assert!(!error.to_string().contains("fixture-private"));
    }
    for env in [
        vec![("AGENT_FETCH_CONTROL_FD".to_string(), "5".to_string())],
        vec![
            ("APP_LITERAL".to_string(), "first".to_string()),
            ("APP_LITERAL".to_string(), "second".to_string()),
        ],
        vec![("APP_LITERAL".to_string(), "nul\0secret".to_string())],
    ] {
        assert!(to_config(env).is_err());
    }
}

fn budget_spec() -> ExecSpec {
    ExecSpec {
        sandbox: Default::default(),
        cgroup_procs: PathBuf::from("/sys/fs/cgroup/fixture/cgroup.procs"),
        program: PathBuf::from("/bin/bash"),
        args: vec!["-lc".to_string(), String::new()],
        cwd: PathBuf::from("/workspace"),
        env: vec![("APP_LITERAL".to_string(), "fixture-private".to_string())],
        rlimits: RlimitSpec::approved_defaults(),
    }
}

#[test]
fn complete_exec_spec_budget_accepts_exact_limit_and_rejects_next_byte() {
    let mut spec = budget_spec();
    let base = serde_json::to_vec(&spec).unwrap().len();
    spec.args[1] = "x".repeat(super::MAX_EXEC_SPEC_BYTES - base);
    assert_eq!(spec.to_config().unwrap().len(), 524_288);
    spec.args[1].push('x');
    let error = spec.to_config().unwrap_err();
    assert!(error.to_string().contains("524288 bytes"), "{error}");
    assert!(!error.to_string().contains("fixture-private"));
}

#[test]
fn exec_spec_debug_omits_environment_and_command_contents() {
    let mut spec = budget_spec();
    spec.args[1] = "private-command-text".to_string();
    let debug = format!("{spec:?}");
    assert!(!debug.contains("fixture-private"));
    assert!(!debug.contains("private-command-text"));
    assert!(!debug.contains("/workspace"));
}

#[tokio::test(flavor = "multi_thread")]
async fn direct_spawn_rejects_oversized_command_with_small_environment() {
    let supervisor = CommandSupervisor::test_direct();
    let target = shell_target(&"x".repeat(super::MAX_EXEC_SPEC_BYTES));
    let error = match supervisor
        .start(
            target,
            vec![("APP_LITERAL".to_string(), "fixture-private".to_string())],
            Duration::from_secs(1),
        )
        .await
    {
        Ok(_) => panic!("oversized command unexpectedly spawned"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("524288 bytes"), "{error}");
    assert!(!error.to_string().contains("fixture-private"));
    assert!(supervisor.health().is_ready());
}

#[tokio::test]
async fn direct_supervisor_reports_normal_exit() {
    let output = CommandSupervisor::test_direct()
        .start(
            shell_target("echo supervised"),
            Vec::new(),
            Duration::from_secs(2),
        )
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(output.termination, Termination::Exited(0));
    assert!(output.stdout.contains("supervised"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn supervisor_reports_the_signal_that_killed_the_command() {
    let output = CommandSupervisor::test_direct()
        .start(
            shell_target("kill -9 $$"),
            Vec::new(),
            Duration::from_secs(2),
        )
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(output.termination, Termination::Signal(9));
}

#[tokio::test]
async fn direct_supervisor_terminates_wall_timeout() {
    let output = CommandSupervisor::test_direct()
        .start(
            shell_target(sleep_command()),
            Vec::new(),
            Duration::from_millis(25),
        )
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(output.termination, Termination::Timeout);
}

#[tokio::test]
async fn direct_supervisor_terminates_cancellation() {
    let handle = CommandSupervisor::test_direct()
        .start(
            shell_target(sleep_command()),
            Vec::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let output = handle.cancel().await.unwrap();
    assert_eq!(output.termination, Termination::Canceled);
}

#[tokio::test]
async fn graceful_shutdown_latches_health_before_cancel_and_drains_active_commands() {
    let supervisor = CommandSupervisor::test_direct();
    let health = supervisor.health();
    let handle = supervisor
        .start(
            shell_target(sleep_command()),
            Vec::new(),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert_eq!(health.active_command_count(), 1);

    let shutdown = tokio::spawn({
        let supervisor = supervisor.clone();
        async move { supervisor.shutdown().await }
    });
    tokio::task::yield_now().await;

    assert!(!health.is_ready());
    assert_eq!(
        health.reason(),
        "bash unavailable: runtime is shutting down"
    );
    assert!(matches!(
        supervisor
            .start(
                shell_target("echo must-not-start"),
                Vec::new(),
                Duration::from_secs(1),
            )
            .await,
        Err(SupervisorError::Unavailable(_))
    ));
    let output = handle.wait().await.unwrap();
    assert_eq!(output.termination, Termination::Canceled);
    shutdown.await.unwrap();
    assert_eq!(health.active_command_count(), 0);
}

#[tokio::test]
async fn dropping_handle_cancels_owner_and_preserves_cleanup_ownership() {
    let cleanup_dir = tempfile::tempdir().unwrap().keep();
    std::fs::write(cleanup_dir.join("owned-by-supervisor"), b"fixture").unwrap();
    let handle = CommandSupervisor::test_direct()
        .start_command(
            crate::cgroup::CommandIdentity::new("drop", "owner", "cleanup"),
            shell_target(sleep_command()),
            Vec::new(),
            Duration::from_secs(5),
            1024,
            Some(cleanup_dir.clone()),
        )
        .await
        .unwrap();

    drop(handle);

    for _ in 0..100 {
        if !cleanup_dir.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "supervisor did not remove {} after handle cancellation",
        cleanup_dir.display()
    );
}

#[tokio::test]
async fn c7_helper_init_stage_failures_emit_one_exact_record_and_latch() {
    for (index, stage) in super::ExecInitStage::ALL.into_iter().enumerate() {
        let encoded = super::ExecStatusRecord { stage, errno: 2 }.encode();
        assert_eq!(encoded, [1, 1, u8::try_from(index + 1).unwrap(), 2]);
        if matches!(
            stage,
            super::ExecInitStage::TargetExec | super::ExecInitStage::WorkingDirectory
        ) {
            // These concern only the one command, see tests_failure_kinds.rs.
            continue;
        }
        let supervisor = CommandSupervisor::test_direct_with_exec_status(
            DirectExecStatus::Payload(encoded.to_vec()),
        );
        let health = supervisor.health();
        let error = supervisor
            .start(shell_target("exit 0"), Vec::new(), Duration::from_secs(1))
            .await
            .unwrap()
            .wait()
            .await
            .unwrap_err();
        assert!(
            matches!(error, SupervisorError::Unavailable(_)),
            "{stage:?}"
        );
        assert!(!health.is_ready(), "{stage:?}");
        assert!(health.reason().contains(&format!("{stage:?}: ")));
        assert_eq!(
            health.summary(),
            Some("bash unavailable: command enforcement failed")
        );
        assert!(matches!(
            supervisor
                .start(shell_target("exit 0"), Vec::new(), Duration::from_secs(1))
                .await,
            Err(SupervisorError::Unavailable(_))
        ));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn c7_spawn_preexec_and_config_writer_failures_latch() {
    // A helper that cannot be started, and one that exits before it reads its config.
    for helper in ["/nonexistent/exec-helper", "/bin/true"] {
        super::tests_launch_failure::failed_launch_leaves_nothing_behind(helper).await;
    }
}

#[tokio::test]
async fn c7_helper_status_clean_eof_accepts_target_exit_one_without_latch() {
    let supervisor = CommandSupervisor::test_direct();
    let output = supervisor
        .start(shell_target("exit 1"), Vec::new(), Duration::from_secs(1))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(output.termination, Termination::Exited(1));
    assert!(supervisor.health().is_ready());
}

#[tokio::test]
async fn short_wall_timeout_during_startup_does_not_latch_health() {
    let supervisor = CommandSupervisor::test_direct_with_exec_status(DirectExecStatus::Pending);
    let output = supervisor
        .start(
            shell_target(sleep_command()),
            Vec::new(),
            Duration::from_millis(10),
        )
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    assert_eq!(output.termination, Termination::Timeout);
    assert!(supervisor.health().is_ready());
}

#[tokio::test]
async fn c7_helper_status_malformed_and_read_failure_latch() {
    for payload in [
        vec![],
        vec![0xa7],
        vec![1],
        vec![1, 1, 1],
        vec![1, 1, 2, 0, 1, 1, 9, 0],
        vec![1, 1, 1, 0, 0],
        vec![2, 1, 1, 0],
        vec![1, 2, 1, 0],
        vec![1, 1, 14, 0],
    ] {
        let supervisor =
            CommandSupervisor::test_direct_with_exec_status(DirectExecStatus::Payload(payload));
        let error = supervisor
            .start(shell_target("exit 0"), Vec::new(), Duration::from_secs(1))
            .await
            .unwrap()
            .wait()
            .await
            .unwrap_err();
        assert!(matches!(error, SupervisorError::Unavailable(_)));
        assert!(!supervisor.health().is_ready());
    }
    let supervisor = CommandSupervisor::test_direct_with_exec_status(DirectExecStatus::ReadError);
    let error = supervisor
        .start(shell_target("exit 0"), Vec::new(), Duration::from_secs(3))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(matches!(error, SupervisorError::Unavailable(_)));
    assert!(!supervisor.health().is_ready());
}

/// A busy machine can need long for the start of a command.
#[tokio::test]
async fn slow_startup_ends_only_this_command() {
    let supervisor = CommandSupervisor::test_direct_with_exec_status(DirectExecStatus::Pending);
    let error = supervisor
        .start(shell_target("exit 0"), Vec::new(), Duration::from_secs(3))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    assert!(matches!(error, SupervisorError::Busy(_)));
    assert!(supervisor.health().is_ready());
}

/// The launcher was about to execute the target before its deadline, or between that and its end.
#[tokio::test]
async fn target_that_may_have_run_is_not_a_shortage() {
    let start = async |ready_after| {
        let supervisor = CommandSupervisor::test_direct_with_late_start(ready_after);
        let target = shell_target("exit 0");
        let command = supervisor.start(target, Vec::new(), Duration::from_secs(3));
        let error = command.await.unwrap().wait().await.unwrap_err();
        assert!(matches!(error, SupervisorError::Command(_)), "{error}");
        assert!(supervisor.health().is_ready());
    };
    let after_the_deadline = super::EXEC_STARTUP_TIMEOUT + Duration::from_millis(50);
    tokio::join!(start(Duration::ZERO), start(after_the_deadline));
}

#[cfg(not(target_os = "linux"))]
#[test]
fn non_linux_production_constructor_is_rejected() {
    let error = CommandSupervisor::production(
        CgroupConfig {
            root: PathBuf::from("unused"),
            limits: CommandLimits::approved_defaults(),
        },
        PathBuf::from("unused-helper"),
    )
    .err()
    .expect("production must fail closed off Linux");

    assert_eq!(
        error.to_string(),
        "agent runtime production execution requires Linux"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cleanup_directory_refuses_symlink_at_leaf_and_ancestor() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let marker = outside.path().join("command");
    std::fs::create_dir(&marker).unwrap();
    let link = root.path().join("jail");
    std::os::unix::fs::symlink(outside.path(), &link).unwrap();
    for path in [&link, &link.join("command")] {
        assert!(super::cleanup_directory(Some(path)).await.is_err());
        assert!(marker.is_dir());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cleanup_directory_repairs_owner_permissions_before_removal() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().unwrap().keep();
    let nested = directory.join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("file"), b"data").unwrap();
    std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o000)).unwrap();

    super::supervision::cleanup_directory(Some(&directory))
        .await
        .unwrap();

    assert!(!directory.exists());
}
