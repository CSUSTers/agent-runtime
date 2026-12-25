use crate::{runtime_security::RuntimeFetchSecurity, workspace_budget::WorkspaceBudget};
use std::{
    collections::HashMap,
    fmt, io,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

mod binding;
#[cfg(target_os = "linux")]
mod control;
#[cfg(target_os = "linux")]
mod guardian;
mod lifecycle;
mod output;
mod protocol;
mod registry;
#[cfg(target_os = "linux")]
mod response;
#[cfg(target_os = "linux")]
mod session;
#[cfg(target_os = "linux")]
mod socket;
#[cfg(target_os = "linux")]
mod terminal;

pub use binding::{CommandBindingLease, CommandLaunch};
pub use lifecycle::{
    BindingDrainError, BindingDrainReceipt, CommandBindingPhase, CommandLifecycleLease,
    ControlReaderOutcome, GuardianReceipt,
};
pub use output::{OutputCommitGuard, OutputCommitOutcome};
pub use protocol::{
    CommandControlPacket, LocalRequestState, LocalResponseState, MAX_COMMAND_CONTROL_PACKET_BYTES,
};

pub const COMMAND_CONTROL_CANCEL_GRACE: Duration = Duration::from_millis(100);
pub const MAX_COMMAND_CONTROL_PACKETS: usize = 20;
pub const MAX_ACTIVE_LOCAL_SESSIONS: usize = 2;
pub const SESSION_JOB_CHANNEL_CAPACITY: usize = 2;
const OWNER_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const PROBE_REUSE: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct RuntimeFetchProxyError {
    category: RuntimeFetchProxyErrorCategory,
    message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuntimeFetchProxyErrorCategory {
    Auth,
    Policy,
    Network,
    Timeout,
    Protocol,
    Internal,
}

impl RuntimeFetchProxyError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            category: RuntimeFetchProxyErrorCategory::Internal,
            message: message.into(),
        }
    }

    fn protocol(message: String) -> Self {
        Self::with_category(RuntimeFetchProxyErrorCategory::Protocol, message)
    }

    fn policy(message: impl Into<String>) -> Self {
        Self::with_category(RuntimeFetchProxyErrorCategory::Policy, message)
    }

    #[cfg(target_os = "linux")]
    fn network(message: impl Into<String>) -> Self {
        Self::with_category(RuntimeFetchProxyErrorCategory::Network, message)
    }

    #[cfg(target_os = "linux")]
    fn timeout(message: impl Into<String>) -> Self {
        Self::with_category(RuntimeFetchProxyErrorCategory::Timeout, message)
    }

    fn with_category(category: RuntimeFetchProxyErrorCategory, message: impl Into<String>) -> Self {
        Self {
            category,
            message: message.into(),
        }
    }

    pub fn category(&self) -> RuntimeFetchProxyErrorCategory {
        self.category
    }
}

impl fmt::Display for RuntimeFetchProxyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RuntimeFetchProxyError {}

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
}

enum ProxyMode {
    Disabled,
    Enabled(RuntimeFetchSecurity),
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
struct ProxyInner {
    mode: ProxyMode,
    workspace_budget: WorkspaceBudget,
    registry: Mutex<HashMap<String, Arc<registry::BindingEntry>>>,
    last_probe: tokio::sync::Mutex<Option<(Instant, bool)>>,
}

impl RuntimeFetchProxy {
    pub fn disabled(workspace_budget: WorkspaceBudget) -> Self {
        Self {
            inner: Arc::new(ProxyInner {
                mode: ProxyMode::Disabled,
                workspace_budget,
                registry: Mutex::new(HashMap::new()),
                last_probe: tokio::sync::Mutex::new(None),
            }),
        }
    }

    pub fn enabled(security: RuntimeFetchSecurity, workspace_budget: WorkspaceBudget) -> Self {
        Self {
            inner: Arc::new(ProxyInner {
                mode: ProxyMode::Enabled(security),
                workspace_budget,
                registry: Mutex::new(HashMap::new()),
                last_probe: tokio::sync::Mutex::new(None),
            }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        matches!(self.inner.mode, ProxyMode::Enabled(_))
    }

    pub fn new_command_id(&self) -> Result<String, RuntimeFetchProxyError> {
        match &self.inner.mode {
            ProxyMode::Enabled(security) => security
                .new_command_id()
                .map_err(|error| RuntimeFetchProxyError::new(error.to_string())),
            ProxyMode::Disabled => {
                let mut bytes = [0_u8; 16];
                getrandom::fill(&mut bytes).map_err(|_| {
                    RuntimeFetchProxyError::new("runtime could not create a command identity")
                })?;
                Ok(crate::hex_string(&bytes))
            }
        }
    }

    pub async fn probe(&self) -> bool {
        match &self.inner.mode {
            ProxyMode::Disabled => false,
            ProxyMode::Enabled(security) => security.probe().await,
        }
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
        let ready = self.probe().await;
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
        crate::runtime_security::default_shell_environment()
    }
}
