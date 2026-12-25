#[cfg(any(test, target_os = "linux"))]
use super::supervisor::SupervisorBackend;
use super::supervisor::{CommandHandle, CommandSupervisor};
use super::*;

mod api;
#[cfg(test)]
mod direct;
mod handle;
#[cfg(target_os = "linux")]
mod production;

/// A command whose process has been started. The process itself is in its `CommandResources`.
#[cfg(any(test, target_os = "linux"))]
struct StartedCommand {
    startup_status: ExecStartupStatusReader,
    cpu_budget: Option<Duration>,
}

impl CommandSupervisor {
    /// Owns `cleanup_dir` from the start, also when the command cannot be started.
    pub async fn start_command_with_launch<F>(
        &self,
        identity: CommandIdentity,
        target: ExecTarget,
        launch_factory: F,
        options: CommandOptions,
        cleanup_dir: Option<PathBuf>,
    ) -> Result<CommandHandle, SupervisorError>
    where
        F: FnOnce() -> Result<CommandLaunch, String>,
    {
        #[cfg(all(not(target_os = "linux"), not(test)))]
        {
            let _ = (identity, target, launch_factory, options, cleanup_dir);
            Err(SupervisorError::Unavailable(
                "agent runtime production execution requires Linux".to_string(),
            ))
        }
        #[cfg(any(target_os = "linux", test))]
        {
            let health = self.inner.health.clone();
            let mut resources = CommandResources::new(self.inner.leftovers.clone(), cleanup_dir);
            let (cancel, cancel_rx) = watch::channel(false);
            let active_command = match health.register(cancel.clone()) {
                Ok(active_command) => active_command,
                Err(error) => {
                    let _ = resources.finish(&health).await;
                    return Err(error);
                }
            };
            let started = match &*self.inner.backend {
                #[cfg(target_os = "linux")]
                SupervisorBackend::Production(backend) => {
                    backend
                        .start(
                            &health,
                            &identity,
                            target,
                            launch_factory,
                            &options,
                            &mut resources,
                        )
                        .await
                }
                #[cfg(test)]
                SupervisorBackend::Direct(backend) => {
                    backend.start(&identity, target, launch_factory, &options, &mut resources)
                }
            };
            let started = match started {
                Ok(started) => started,
                Err(error) => {
                    let _ = resources.finish(&health).await;
                    return Err(error);
                }
            };
            let child = resources.child.as_mut();
            let stdin = child.and_then(|child| child.stdin.take());
            let (target_started, wait_for_start) = oneshot::channel();
            let command = supervision::SuperviseCommand {
                resources,
                cgroup_name: identity.cgroup_name(),
                cancel: cancel_rx,
                started: target_started,
                wall_timeout: options.timeout,
                cpu_budget: started.cpu_budget,
                startup_status: started.startup_status,
                output: options.output,
                health,
            };
            let result = tokio::spawn(async move {
                let _active_command = active_command;
                supervision::supervise_command(command).await
            });
            Ok(CommandHandle {
                cancel: Some(cancel),
                started: wait_for_start,
                stdin,
                result: Some(result),
            })
        }
    }
}
