use crate::{
    fetch_policy::{NO_FETCH_POLICY, PUBLIC_POLICY},
    fetch_protocol::{ErrorCode, FetchCredentials},
    runtime_security::RuntimeFetchSecurity,
    workspace_budget::WorkspaceBudget,
};
use std::{
    fmt, io,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

mod binding;
#[cfg(target_os = "linux")]
mod control;
mod lifecycle;
mod output;
mod protocol;
#[cfg(target_os = "linux")]
mod response;
#[cfg(target_os = "linux")]
mod session;
#[cfg(target_os = "linux")]
mod socket;

pub use binding::CommandLaunch;
pub use lifecycle::{CommandLifecycleLease, DrainTimeout};
pub use output::OutputCommitGuard;
pub use protocol::{CommandControlPacket, MAX_COMMAND_CONTROL_PACKET_BYTES};

pub const COMMAND_CONTROL_CANCEL_GRACE: Duration = Duration::from_millis(100);
/// Requests of one command that may wait for others to finish. Each of them occupies a file
/// descriptor of the runtime.
#[cfg(target_os = "linux")]
const MAX_QUEUED_SESSIONS: usize = 32;
const PROBE_REUSE: Duration = Duration::from_secs(5);
const FETCH_DISABLED: &str = "fetch is disabled in this runtime";

#[derive(Debug)]
pub struct RuntimeFetchProxyError {
    code: ErrorCode,
    message: String,
}

impl RuntimeFetchProxyError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            code: ErrorCode::Internal,
            message: message.into(),
        }
    }

    fn protocol(message: String) -> Self {
        Self::with_code(ErrorCode::Protocol, message)
    }

    fn policy(message: impl Into<String>) -> Self {
        Self::with_code(ErrorCode::Policy, message)
    }

    #[cfg(target_os = "linux")]
    fn network(message: impl Into<String>) -> Self {
        Self::with_code(ErrorCode::Network, message)
    }

    #[cfg(target_os = "linux")]
    fn timeout(message: impl Into<String>) -> Self {
        Self::with_code(ErrorCode::Timeout, message)
    }

    fn with_code(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> ErrorCode {
        self.code
    }
}

impl fmt::Display for RuntimeFetchProxyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RuntimeFetchProxyError {}

#[cfg(target_os = "linux")]
fn state_error(message: &'static str) -> RuntimeFetchProxyError {
    RuntimeFetchProxyError::protocol(message.to_string())
}

fn output_error(error: io::Error) -> RuntimeFetchProxyError {
    if matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    ) {
        return RuntimeFetchProxyError::policy("underlying filesystem capacity is insufficient");
    }
    RuntimeFetchProxyError::new(format!("proxy output failed: {error}"))
}

#[derive(Clone)]
pub struct RuntimeFetchProxy {
    inner: Arc<ProxyInner>,
    policy: Arc<str>,
    credentials: FetchCredentials,
    tunnels: bool,
}

enum ProxyMode {
    Disabled,
    Enabled(RuntimeFetchSecurity),
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct ProxyInner {
    mode: ProxyMode,
    workspace_budget: WorkspaceBudget,
    /// Of all commands.
    lifecycle: CommandLifecycleLease,
    last_probe: tokio::sync::Mutex<Option<(Instant, bool)>>,
    /// Only changes are logged.
    logged_probe: Mutex<Option<Result<String, String>>>,
}

impl RuntimeFetchProxy {
    pub fn disabled(workspace_budget: WorkspaceBudget) -> Self {
        Self::new(ProxyMode::Disabled, workspace_budget)
    }

    pub fn enabled(security: RuntimeFetchSecurity, workspace_budget: WorkspaceBudget) -> Self {
        Self::new(ProxyMode::Enabled(security), workspace_budget)
    }

    fn new(mode: ProxyMode, workspace_budget: WorkspaceBudget) -> Self {
        Self {
            inner: Arc::new(ProxyInner {
                mode,
                workspace_budget,
                lifecycle: CommandLifecycleLease::default(),
                last_probe: tokio::sync::Mutex::new(None),
                logged_probe: Mutex::new(None),
            }),
            policy: PUBLIC_POLICY.into(),
            credentials: FetchCredentials::new(),
            tunnels: false,
        }
    }

    /// The policy for the next commands. The broker rejects names that it does not know.
    pub fn with_policy(mut self, policy: &str) -> Self {
        self.policy = policy.into();
        self
    }

    /// For the next commands. The broker ignores names that their policy does not use.
    pub fn with_credentials(mut self, credentials: FetchCredentials) -> Self {
        self.credentials = credentials;
        self
    }

    /// The next commands may open tunnels, if their policy allows it. Only for sandboxes with their
    /// own network: elsewhere other processes could use the proxy that listens for the command.
    pub fn with_tunnels(mut self) -> Self {
        self.tunnels = true;
        self
    }

    /// The policy that really applies.
    pub fn policy(&self) -> &str {
        if self.is_enabled() {
            &self.policy
        } else {
            NO_FETCH_POLICY
        }
    }

    pub fn is_enabled(&self) -> bool {
        matches!(self.inner.mode, ProxyMode::Enabled(_))
    }

    /// Whether commands can use fetch, or why not. If they can, the text names limits of the
    /// broker that are lower than those of the runtime.
    pub async fn probe(&self) -> Result<String, String> {
        let ProxyMode::Enabled(security) = &self.inner.mode else {
            return Err(FETCH_DISABLED.to_string());
        };
        let result = security.probe().await.map_err(|error| error.to_string());
        let mut logged = self
            .inner
            .logged_probe
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if logged.as_ref() != Some(&result) {
            match &result {
                Ok(warning) if warning.is_empty() => tracing::info!("fetch broker is ready"),
                Ok(warning) => tracing::warn!("fetch broker is ready with lower limits: {warning}"),
                Err(reason) => tracing::warn!("fetch broker unavailable: {reason}"),
            }
            *logged = Some(result.clone());
        }
        result
    }

    /// Like `probe`, but reuses a result of the last few seconds. Concurrent callers wait for the
    /// same probe, so callers without a token cannot keep the broker busy.
    pub async fn recently_ready(&self) -> bool {
        let mut last_probe = self.inner.last_probe.lock().await;
        if let Some((at, ready)) = *last_probe
            && at.elapsed() < PROBE_REUSE
        {
            return ready;
        }
        let ready = self.probe().await.is_ok();
        *last_probe = Some((Instant::now(), ready));
        ready
    }

    pub fn policy_version(&self) -> &str {
        match &self.inner.mode {
            ProxyMode::Disabled => "",
            ProxyMode::Enabled(security) => security.policy_version(),
        }
    }

    pub fn socket_path(&self) -> Option<&Path> {
        match &self.inner.mode {
            ProxyMode::Disabled => None,
            ProxyMode::Enabled(security) => Some(security.socket_path()),
        }
    }

    pub fn shell_environment(&self) -> Vec<(String, String)> {
        let mut environment = crate::runtime_security::default_shell_environment();
        if let ProxyMode::Enabled(security) = &self.inner.mode {
            environment.push((
                crate::fetch_limits::REQUEST_BYTES_VARIABLE.to_string(),
                security.max_request_bytes().to_string(),
            ));
        }
        environment
    }
}
