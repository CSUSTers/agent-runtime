use super::super::supervisor::ProductionBackend;
use super::super::*;
use super::StartedCommand;

impl ProductionBackend {
    pub(super) async fn start(
        &self,
        health: &BashHealth,
        identity: &CommandIdentity,
        target: ExecTarget,
        launch_factory: impl FnOnce() -> Result<CommandLaunch, String>,
        options: &CommandOptions,
        resources: &mut CommandResources,
    ) -> Result<StartedCommand, SupervisorError> {
        let start_failure = |detail: String, error: Option<&io::Error>| {
            if error.is_some_and(is_shortage) {
                return SupervisorError::Busy(detail);
            }
            health.latch_enforcement_failure(detail.as_str());
            SupervisorError::Unavailable(detail)
        };
        let group = {
            let cgroups = self.cgroups.clone();
            let identity = identity.clone();
            tokio::task::spawn_blocking(move || cgroups.create(&identity))
                .await
                .map_err(|error| start_failure(error.to_string(), None))?
                .map_err(|error| start_failure(error.to_string(), error.io_error()))?
        };
        let cgroup_procs = group.procs_path().to_path_buf();
        resources.cgroup = Some(group);

        let launch = launch_factory().map_err(|error| {
            SupervisorError::Spawn(format!("prepare command environment failed: {error}"))
        })?;
        resources.lifecycle = Some(launch.lifecycle);
        let spec = ExecSpec {
            sandbox: launch.sandbox,
            cgroup_procs,
            program: target.program,
            args: target.args,
            cwd: target.cwd,
            env: launch.environment,
            rlimits: self.rlimits.clone(),
        };
        let spawned = spawn_exec_helper_with_control_async(
            &self.exec_helper,
            &spec,
            launch.control_source,
            options.stdio(),
        )
        .await
        .map_err(|error| match error.io_error() {
            Some(source) => start_failure(error.to_string(), Some(source)),
            None => error.into(),
        })?;
        resources.child = Some(spawned.child);
        Ok(StartedCommand {
            startup_status: spawned.status,
            cpu_budget: self
                .cgroups
                .limits()
                .reachable_cpu_budget(options.timeout)
                .filter(|_| options.cpu_budget),
        })
    }
}
