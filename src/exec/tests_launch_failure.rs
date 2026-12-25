use super::{
    CommandOptions, CommandSupervisor, ExecTarget, SupervisorError,
    supervisor::test_support::fixture_cgroups, tests_cleanup::Logs,
};
use crate::{
    cgroup::{CgroupConfig, CommandIdentity, CommandLimits},
    runtime_fetch_proxy::RuntimeFetchProxy,
    workspace_budget::WorkspaceBudget,
};
use std::time::Duration;

fn target() -> ExecTarget {
    ExecTarget {
        program: "/bin/true".into(),
        args: Vec::new(),
        cwd: "/".into(),
    }
}

pub(super) async fn failed_launch_leaves_nothing_behind(helper: &str) {
    let root = tempfile::tempdir().unwrap();
    let supervisor =
        CommandSupervisor::test_production(fixture_cgroups(root.path()), helper.into());
    let workspace = tempfile::tempdir().unwrap();
    let proxy = RuntimeFetchProxy::disabled(WorkspaceBudget::new(workspace.path(), 1024).unwrap());
    let timeout = Duration::from_secs(1);
    let launch = proxy
        .bind_command("ns", "run", "cmd".to_string(), timeout, supervisor.health())
        .unwrap()
        .into_launch(proxy.shell_environment())
        .unwrap();
    let identity = CommandIdentity::new("ns", "run", "cmd");
    let cgroup = root.path().join(identity.cgroup_name());
    let prepared_in = cgroup.clone();

    let result = supervisor
        .start_command_with_launch(
            identity,
            target(),
            move || {
                assert!(prepared_in.is_dir());
                Ok(launch)
            },
            CommandOptions::new(timeout, 1024),
            None,
        )
        .await;

    // A missing helper usually makes the spawn fail. If one of the descriptors 3 to 5 is free in
    // this process, the error pipe of the standard library can land there and is replaced by the
    // helper's descriptors, and then the failure is only visible in the startup status.
    let result = match result {
        Ok(command) => command.wait().await.map(drop),
        Err(error) => Err(error),
    };
    assert!(result.is_err(), "{helper}");
    assert!(!supervisor.health().is_ready(), "{helper}");
    assert!(!cgroup.exists(), "{helper}");
    assert_eq!(proxy.active_binding_count().unwrap(), 0);
    assert_eq!(supervisor.inner.leftovers.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn launcher_that_does_not_read_its_config_is_killed() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = tempfile::tempdir().unwrap();
    let helper = fixture.path().join("helper");
    std::fs::write(&helper, "#!/bin/sh\nexec sleep 1000\n").unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let root = tempfile::tempdir().unwrap();
    let supervisor = CommandSupervisor::test_production(fixture_cgroups(root.path()), helper);
    // More than the pipe holds.
    let target = ExecTarget {
        args: vec!["x".repeat(100_000)],
        ..target()
    };

    let result = supervisor
        .start(target, Vec::new(), Duration::from_secs(1000))
        .await;

    let error = result.err().unwrap();
    assert!(matches!(error, SupervisorError::Busy(_)), "{error}");
    assert!(supervisor.health().is_ready());
}

#[tokio::test]
async fn failed_cgroup_creation_is_logged_and_does_not_prepare_the_command() {
    let logs = Logs::capture();
    let root = tempfile::tempdir().unwrap();
    let supervisor = CommandSupervisor::test_production(
        fixture_cgroups(root.path()),
        "/nonexistent/exec-helper".into(),
    );
    let identity = CommandIdentity::new("ns", "run", "cmd");
    // A file with the same name makes the directory creation fail.
    std::fs::write(root.path().join(identity.cgroup_name()), b"taken").unwrap();

    let result = supervisor
        .start_command_with_launch(
            identity,
            target(),
            || panic!("the command must not be prepared"),
            CommandOptions::new(Duration::from_secs(1), 1024),
            None,
        )
        .await;

    assert!(result.is_err());
    let errors = logs.errors();
    assert_eq!(errors.len(), 1, "{errors:?}");
    let detail = errors[0]["detail"].as_str().unwrap();
    assert!(detail.contains("File exists"), "{detail}");
}

#[test]
fn bash_is_unavailable_if_close_range_does_not_work() {
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};

    // The filter applies only to this new thread.
    let error = std::thread::spawn(|| {
        let filter: BpfProgram = SeccompFilter::new(
            [(libc::SYS_close_range, Vec::new())].into(),
            SeccompAction::Allow,
            SeccompAction::Errno(libc::ENOSYS as u32),
            std::env::consts::ARCH.try_into().unwrap(),
        )
        .unwrap()
        .try_into()
        .unwrap();
        crate::sandbox::set_no_new_privs().unwrap();
        seccompiler::apply_filter(&filter).unwrap();
        CommandSupervisor::production(
            CgroupConfig {
                root: "/".into(),
                limits: CommandLimits::approved_defaults(),
            },
            "/bin/true".into(),
        )
        .err()
        .unwrap()
    })
    .join()
    .unwrap();

    assert!(error.to_string().contains("close_range"), "{error}");
}
