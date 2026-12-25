use super::*;
use crate::cgroup::CommandLimits;

/// Command cgroups in an ordinary directory, with the control files that the kernel provides.
pub(in crate::exec) fn fixture_cgroups(root: &Path) -> CgroupManager {
    for (name, content) in [
        ("cgroup.controllers", "pids memory cpu"),
        ("cgroup.subtree_control", "pids memory cpu"),
        ("cgroup.procs", ""),
        ("cgroup.kill", ""),
    ] {
        std::fs::write(root.join(name), content).unwrap();
    }
    let limits = CommandLimits {
        cleanup_timeout: Duration::from_millis(200),
        ..CommandLimits::approved_defaults()
    };
    CgroupManager::validate(root, limits).unwrap()
}

/// Identity of the commands started with [`CommandSupervisor::start`].
pub(in crate::exec) fn test_identity() -> CommandIdentity {
    CommandIdentity::new("namespace", "run", "command")
}

impl CommandSupervisor {
    #[cfg(target_os = "linux")]
    pub(in crate::exec) fn test_production(cgroups: CgroupManager, exec_helper: PathBuf) -> Self {
        Self::with_backend(SupervisorBackend::Production(ProductionBackend {
            cgroups,
            exec_helper,
            rlimits: RlimitSpec::approved_defaults(),
        }))
    }

    pub fn test_direct() -> Self {
        Self::test_direct_with_exec_status(DirectExecStatus::Payload(
            status::EXEC_STATUS_READY.to_vec(),
        ))
    }

    /// The launcher reports this failure for every command.
    pub(crate) fn test_direct_with_failure(record: ExecStatusRecord) -> Self {
        Self::test_direct_with_exec_status(DirectExecStatus::Payload(record.encode().to_vec()))
    }

    /// The deadline for the start of every command passes. `ready_after` is when its launcher was
    /// about to execute the target.
    pub(crate) fn test_direct_with_late_start(ready_after: Duration) -> Self {
        Self::test_direct_with_exec_status(DirectExecStatus::Late(ready_after))
    }

    pub(in crate::exec) fn test_direct_with_exec_status(exec_status: DirectExecStatus) -> Self {
        Self::with_backend(SupervisorBackend::Direct(DirectBackend {
            cgroups: None,
            cpu_budget: Duration::MAX,
            exec_status,
        }))
    }

    pub(in crate::exec) fn test_direct_with_cgroups(
        cgroups: CgroupManager,
        cpu_budget: Duration,
    ) -> Self {
        Self::with_backend(SupervisorBackend::Direct(DirectBackend {
            cgroups: Some(cgroups),
            cpu_budget,
            exec_status: DirectExecStatus::Payload(status::EXEC_STATUS_READY.to_vec()),
        }))
    }

    fn with_backend(backend: SupervisorBackend) -> Self {
        Self::new(SupervisorInner {
            backend: Arc::new(backend),
            health: BashHealth::ready(),
            leftovers: Leftovers::default(),
        })
    }

    pub(in crate::exec) async fn start(
        &self,
        target: ExecTarget,
        env: Vec<(String, String)>,
        timeout: Duration,
    ) -> Result<CommandHandle, SupervisorError> {
        self.start_command(test_identity(), target, env, timeout, 12_000, None)
            .await
    }
}
