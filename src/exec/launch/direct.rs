use super::super::supervisor::{DirectBackend, DirectExecStatus};
use super::super::*;
use super::StartedCommand;
use futures_util::stream::{self, StreamExt as _};
use tokio_util::io::StreamReader;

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
            startup_status: self.exec_status.open(),
            cpu_budget: Some(self.cpu_budget),
        })
    }
}

impl DirectExecStatus {
    fn open(&self) -> StartupStatus {
        let content = match self {
            Self::Payload(payload) => {
                stream::iter([Ok(bytes::Bytes::from(payload.clone()))]).boxed()
            }
            Self::Late(ready_after) => {
                let end = EXEC_STARTUP_TIMEOUT + Duration::from_millis(100);
                let ready = status::EXEC_STATUS_READY.to_vec();
                stream::iter([(*ready_after, ready), (end - *ready_after, Vec::new())])
                    .then(|(delay, bytes)| async move {
                        tokio::time::sleep(delay).await;
                        Ok(bytes::Bytes::from(bytes))
                    })
                    .boxed()
            }
            Self::Pending => stream::pending().boxed(),
            Self::ReadError => stream::iter([Err(io::Error::other("injected"))]).boxed(),
        };
        StartupStatus {
            pipe: Box::pin(StreamReader::new(content)),
            timeout: EXEC_STARTUP_TIMEOUT,
        }
    }
}

fn spawn_direct(
    target: ExecTarget,
    env: Vec<(String, String)>,
    stdin: Stdio,
) -> Result<Child, SupervisorError> {
    let spec = ExecSpec {
        sandbox: ExecSandboxSpec::default(),
        cgroup_procs: PathBuf::new(),
        program: target.program,
        args: target.args,
        cwd: target.cwd,
        env,
        rlimits: RlimitSpec::approved_defaults(),
    };
    spec.to_config()?;
    let mut command = Command::new(spec.program);
    command.args(spec.args);
    command.current_dir(spec.cwd);
    command.env_clear();
    command.envs(spec.env);
    command.stdin(stdin);
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(target_os = "linux")]
    {
        let filters = sandbox::build_untrusted_seccomp(sandbox::SeccompProfile::ProotCompat)
            .map_err(|error| SupervisorError::Spawn(error.to_string()))?;
        unsafe {
            command.pre_exec(move || {
                sandbox::set_no_new_privs()
                    .and_then(|()| sandbox::apply_untrusted_seccomp_filters(&filters))
                    .map_err(|error| io::Error::other(error.to_string()))
            });
        }
    }
    command
        .spawn()
        .map_err(|error| SupervisorError::Spawn(format!("command failed: {error}")))
}
