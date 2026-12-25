#[cfg(target_os = "linux")]
use super::ProxyMode;
use super::{CommandLifecycleLease, RuntimeFetchProxy, RuntimeFetchProxyError};
use crate::exec::ExecSandboxSpec;
#[cfg(target_os = "linux")]
use crate::{
    fetch_limits::{DEFAULT_CONCURRENCY, DEFAULT_REQUESTS},
    fetch_policy::NO_FETCH_POLICY,
    fetch_protocol::FetchCredentials,
    identity::namespace_storage_key,
    runtime_security::IssuedFetchCommand,
    workspace_budget::WorkspaceBudget,
};
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::{path::PathBuf, sync::Arc};

pub struct CommandLaunch {
    pub(crate) sandbox: ExecSandboxSpec,
    pub environment: Vec<(String, String)>,
    pub lifecycle: CommandLifecycleLease,
    #[cfg(target_os = "linux")]
    pub control_source: std::os::fd::OwnedFd,
}

/// What the sessions of a command have in common.
#[cfg(target_os = "linux")]
pub(super) struct CommandContext {
    pub(super) lifecycle: CommandLifecycleLease,
    pub(super) namespace_key: String,
    pub(super) workspace_budget: WorkspaceBudget,
    pub(super) issued: Option<IssuedFetchCommand>,
    pub(super) credentials: FetchCredentials,
    pub(super) broker_socket: Option<PathBuf>,
    pub(super) tunnels: bool,
    pub(super) session_permits: tokio::sync::Semaphore,
}

impl RuntimeFetchProxy {
    /// The caller may replace the environment and the sandbox.
    pub fn bind_command(
        &self,
        namespace: &str,
        run_id: &str,
        command_id: String,
        effective_timeout: Duration,
    ) -> Result<CommandLaunch, RuntimeFetchProxyError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (namespace, run_id, command_id, effective_timeout);
            CommandLaunch::unavailable(self.shell_environment())
        }
        #[cfg(target_os = "linux")]
        {
            use std::time::SystemTime;

            let (runtime_endpoint, command_endpoint) =
                super::socket::command_control_socket_pair()?;
            // SAFETY: the owned descriptor stays open and unchanged as long as the `AsyncFd`.
            let runtime_endpoint = unsafe { tokio::io::unix::AsyncFd::register(runtime_endpoint) }
                .map_err(|error| {
                    RuntimeFetchProxyError::new(format!("register command-control socket: {error}"))
                })?;
            let (issued, broker_socket) = match &self.inner.mode {
                ProxyMode::Disabled => (None, None),
                ProxyMode::Enabled(security) if self.policy() == NO_FETCH_POLICY => {
                    (None, Some(security.socket_path().to_path_buf()))
                }
                ProxyMode::Enabled(security) => {
                    let issued = security
                        .issue_for_command(
                            namespace,
                            run_id,
                            command_id,
                            self.policy(),
                            effective_timeout,
                            SystemTime::now(),
                        )
                        .map_err(|error| RuntimeFetchProxyError::new(error.to_string()))?;
                    (Some(issued), Some(security.socket_path().to_path_buf()))
                }
            };
            let (max_concurrency, max_requests) = issued
                .as_ref()
                .map_or((DEFAULT_CONCURRENCY, DEFAULT_REQUESTS), |issued| {
                    (issued.claims.max_concurrency, issued.claims.max_requests)
                });
            let max_concurrency = usize::from(max_concurrency);
            let lifecycle = self.inner.lifecycle.for_command();
            let context = Arc::new(CommandContext {
                lifecycle: lifecycle.clone(),
                namespace_key: namespace_storage_key(namespace),
                workspace_budget: self.inner.workspace_budget.clone(),
                issued,
                credentials: self.credentials.clone(),
                broker_socket,
                tunnels: self.tunnels,
                session_permits: tokio::sync::Semaphore::new(max_concurrency),
            });
            lifecycle.spawn(super::control::serve_requests(
                runtime_endpoint,
                context,
                max_requests,
                max_concurrency + super::MAX_QUEUED_SESSIONS,
            ));
            Ok(CommandLaunch {
                sandbox: ExecSandboxSpec::default(),
                environment: self.shell_environment(),
                lifecycle,
                control_source: command_endpoint,
            })
        }
    }

    /// Ends the sessions of all commands.
    pub async fn shutdown(&self) -> Result<(), super::DrainTimeout> {
        self.inner.lifecycle.revoke_and_wait().await
    }
}

impl CommandLaunch {
    pub fn unavailable(environment: Vec<(String, String)>) -> Result<Self, RuntimeFetchProxyError> {
        Ok(Self {
            sandbox: ExecSandboxSpec::default(),
            environment,
            lifecycle: CommandLifecycleLease::default(),
            #[cfg(target_os = "linux")]
            control_source: super::socket::command_control_socket_pair()?.1,
        })
    }
}
