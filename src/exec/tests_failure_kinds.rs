//! Which failures of a command make bash unavailable, and which concern only this command.

use super::{
    CommandSupervisor, ExecInitStage, ExecStatusRecord, ExecTarget, SupervisorError,
    supervisor::DirectExecStatus,
};
use std::time::Duration;

/// Runs a command whose launcher reports this failure. Returns whether bash is ready afterwards.
async fn start_failing(stage: ExecInitStage, errno: i32) -> (SupervisorError, bool) {
    let errno = u8::try_from(errno).unwrap();
    let record = ExecStatusRecord { stage, errno };
    let supervisor = CommandSupervisor::test_direct_with_exec_status(DirectExecStatus::Payload(
        record.encode().to_vec(),
    ));
    let target = ExecTarget {
        program: "bash".into(),
        args: vec!["-c".into(), "exit 0".into()],
        cwd: "/".into(),
    };
    let error = supervisor
        .start(target, Vec::new(), Duration::from_secs(5))
        .await
        .unwrap()
        .wait()
        .await
        .unwrap_err();
    (error, supervisor.health().is_ready())
}

#[tokio::test]
async fn temporary_shortage_does_not_make_bash_unavailable() {
    for stage in [
        ExecInitStage::NamespaceEnter,
        ExecInitStage::MountRoot,
        ExecInitStage::TargetExec,
    ] {
        for errno in [libc::EAGAIN, libc::ENOMEM, libc::EMFILE, libc::ENFILE] {
            let (error, ready) = start_failing(stage, errno).await;
            assert!(matches!(error, SupervisorError::Busy(_)), "{error}");
            assert!(ready, "{stage:?} {errno}");
        }
    }
}

/// The kernel uses the same error for its limits for namespaces and for a full disk.
#[tokio::test]
async fn full_disk_is_told_apart_from_the_limits_for_namespaces() {
    let (error, ready) = start_failing(ExecInitStage::NamespaceEnter, libc::ENOSPC).await;
    assert!(matches!(error, SupervisorError::Busy(_)), "{error}");
    assert!(ready);

    for errno in [libc::ENOSPC, libc::EDQUOT] {
        let (error, ready) = start_failing(ExecInitStage::MountRoot, errno).await;
        assert!(matches!(error, SupervisorError::DiskFull(_)), "{error}");
        assert!(ready, "{errno}");
    }
}

#[tokio::test]
async fn problem_of_the_request_does_not_make_bash_unavailable() {
    let (error, ready) = start_failing(ExecInitStage::WorkingDirectory, libc::ENOENT).await;
    assert!(
        matches!(&error, SupervisorError::WorkingDirectory(source)
            if source.raw_os_error() == Some(libc::ENOENT)),
        "{error}"
    );
    assert!(ready);

    let (error, ready) = start_failing(ExecInitStage::TargetExec, libc::ENOENT).await;
    assert!(matches!(error, SupervisorError::Command(_)), "{error}");
    assert!(ready);
}

#[tokio::test]
async fn failed_isolation_makes_bash_unavailable() {
    for stage in [
        ExecInitStage::CgroupJoin,
        ExecInitStage::MountRoot,
        ExecInitStage::Seccomp,
    ] {
        let (error, ready) = start_failing(stage, libc::EPERM).await;
        assert!(matches!(error, SupervisorError::Unavailable(_)), "{error}");
        assert!(!ready, "{stage:?}");
    }
}
