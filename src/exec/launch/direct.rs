use super::super::supervisor::{
    DirectBackend, DirectExecStatus, ErrorExecStatus, PendingExecStatus,
};
use super::super::*;
use super::StartedCommand;

impl DirectBackend {
    pub(super) fn start(
        &self,
        identity: &CommandIdentity,
        target: ExecTarget,
        launch_factory: impl FnOnce() -> Result<CommandLaunch, String>,
        options: &CommandOptions,
        resources: &mut CommandResources,
    ) -> Result<StartedCommand, SupervisorError> {
        resources.cgroup = self
            .cgroups
            .as_ref()
            .map(|cgroups| cgroups.create(identity))
            .transpose()?;
        let launch = launch_factory().map_err(SupervisorError::Spawn)?;
        resources.lifecycle = Some(launch.lifecycle);
        resources.child = Some(spawn_direct(target, launch.environment, options.stdio())?);
        Ok(StartedCommand {
            startup_status: ExecStartupStatusReader::from_stream(match &self.exec_status {
                DirectExecStatus::Payload(payload) => {
                    Box::pin(std::io::Cursor::new(payload.clone()))
                }
                DirectExecStatus::Pending => Box::pin(PendingExecStatus),
                DirectExecStatus::ReadError => Box::pin(ErrorExecStatus),
            }),
            cpu_budget: Some(self.cpu_budget),
        })
    }
}
