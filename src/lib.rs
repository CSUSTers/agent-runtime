// Some test helpers are used only by tests that need Linux.
#![cfg_attr(all(test, not(target_os = "linux")), allow(dead_code))]

use axum::Router;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc, time::Duration};

pub mod audit;
mod bash;
pub mod cgroup;
pub mod config;
mod duration;
pub mod error;
pub mod exec;
pub mod fetch_auth;
pub mod fetch_broker;
pub mod fetch_cli;
pub mod fetch_policy;
pub mod fetch_protocol;
pub mod healthcheck;
mod http;
pub mod identity;
pub mod metrics;
pub mod namespace_gate;
mod runtime_env;
pub mod runtime_fetch_proxy;
pub mod runtime_security;
pub mod sandbox;
pub mod scan;
#[cfg(target_os = "linux")]
pub mod self_check;
pub mod serve;
pub mod skills;
#[cfg(test)]
mod tests;
pub mod trace;
pub mod workspace_budget;
mod workspace_fs;

pub use error::RuntimeError;
pub use http::RuntimeAuth;

use config::{ConfiguredSandboxMode, LandlockPolicy};
use exec::{BashHealth, CommandSupervisor};
use metrics::Metrics;
use namespace_gate::NamespaceGate;
use runtime_fetch_proxy::RuntimeFetchProxy;
use trace::JsonlTraceSink;
use workspace_budget::WorkspaceBudget;

#[derive(Clone)]
pub struct AppState {
    pub workspace_root: PathBuf,
    pub skills_root: Option<PathBuf>,
    pub skill_snapshot: skills::FrozenSkillSnapshot,
    pub auth: RuntimeAuth,
    pub max_output_chars: usize,
    /// Every JSON body is buffered in memory up to this size.
    pub max_json_body_bytes: usize,
    pub command_timeout: Duration,
    pub trace_sink: JsonlTraceSink,
    pub metrics: Arc<Metrics>,
    pub bash_sandbox: ResolvedSandbox,
    pub command_supervisor: Option<CommandSupervisor>,
    pub bash_health: BashHealth,
    pub fetch_proxy: RuntimeFetchProxy,
    pub require_fetch_for_readiness: bool,
    pub workspace_budget: WorkspaceBudget,
    pub namespace_gate: NamespaceGate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BashSandboxMode {
    #[cfg(test)]
    None,
    Namespace,
    Proot,
    #[default]
    Unavailable,
}

impl BashSandboxMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            #[cfg(test)]
            Self::None => "none",
            Self::Namespace => "namespace",
            Self::Proot => "proot",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ResolvedSandbox {
    pub effective: BashSandboxMode,
    pub configured: ConfiguredSandboxMode,
    pub landlock_policy: LandlockPolicy,
    pub fallback_reason: Option<String>,
    pub landlock_abi: u32,
    pub landlock_error: Option<String>,
    /// Commands cannot use 127.0.0.1.
    pub loopback_error: Option<String>,
    pub ptrace_blocked: bool,
    pub readonly_paths: Vec<exec::ReadonlyPath>,
    /// This version of proot can end with the command. Older ones wait for background processes.
    pub proot_kill_on_exit: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct SandboxProbeResult {
    pub namespace_ok: bool,
    pub namespace_error: Option<String>,
    /// The probe itself did not work, so it is unknown whether namespaces do.
    pub probe_error: Option<String>,
    pub landlock_abi: u32,
    pub landlock_ok: bool,
    pub landlock_error: Option<String>,
    pub loopback_error: Option<String>,
    pub proot_ok: bool,
    pub proot_error: Option<String>,
    pub proot_kill_on_exit: bool,
}

pub fn resolve_sandbox(
    configured: ConfiguredSandboxMode,
    landlock_policy: LandlockPolicy,
    probe: SandboxProbeResult,
) -> Result<ResolvedSandbox, String> {
    let mut resolved = ResolvedSandbox {
        configured,
        landlock_policy,
        ..Default::default()
    };
    match configured {
        ConfiguredSandboxMode::Proot if landlock_policy == LandlockPolicy::Required => {
            return Err("proot cannot enforce required Landlock".into());
        }
        ConfiguredSandboxMode::Proot => {}
        _ if probe.namespace_ok => {
            resolved.effective = BashSandboxMode::Namespace;
            resolved.ptrace_blocked = true;
            resolved.loopback_error = probe.loopback_error;
            match landlock_policy {
                LandlockPolicy::Off => {}
                _ if probe.landlock_ok => resolved.landlock_abi = probe.landlock_abi,
                LandlockPolicy::Required => {
                    return Err(probe
                        .landlock_error
                        .unwrap_or_else(|| "Landlock unavailable".into()));
                }
                LandlockPolicy::Auto => resolved.landlock_error = probe.landlock_error,
            }
            return Ok(resolved);
        }
        _ if probe.probe_error.is_some() => return Err(probe.probe_error.unwrap_or_default()),
        _ => {
            let reason = probe
                .namespace_error
                .unwrap_or_else(|| "namespace unavailable".into());
            if landlock_policy == LandlockPolicy::Required {
                return Err(reason);
            }
            if configured == ConfiguredSandboxMode::Namespace {
                return Err(format!(
                    "{reason}; the host or the container must allow unprivileged user namespaces, or AGENT_RUNTIME_BASH_SANDBOX must be auto or proot, whose isolation is weaker"
                ));
            }
            resolved.fallback_reason = Some(reason);
        }
    }
    if !probe.proot_ok {
        let error = probe
            .proot_error
            .unwrap_or_else(|| "proot unavailable".into());
        return Err(match resolved.fallback_reason {
            Some(reason) => format!("{reason}; {error}"),
            None => error,
        });
    }
    resolved.effective = BashSandboxMode::Proot;
    resolved.proot_kill_on_exit = probe.proot_kill_on_exit;
    Ok(resolved)
}

#[derive(Clone, Debug, Deserialize)]
pub struct CommonRequest {
    pub namespace: String,
    pub run_id: String,
    #[serde(default = "default_cwd")]
    pub cwd: String,
}

#[derive(Debug, Deserialize)]
pub struct ReadRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct ReadBytesRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
    #[serde(default)]
    pub max_bytes: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct GrepRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub pattern: String,
    #[serde(default)]
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct WriteRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct EditRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
    pub patch: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BashRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub command: String,
    #[serde(default)]
    pub timeout: String,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub bash_env_version: Option<u32>,
    #[serde(default)]
    pub env: runtime_env::ApplicationEnv,
    #[serde(default, deserialize_with = "runtime_env::deserialize_skill_layers")]
    pub skill_env: Vec<runtime_env::SkillEnvLayer>,
}

#[derive(Debug, Deserialize)]
pub struct ResetRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct TextResponse {
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub content: String,
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub output: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub bytes: usize,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WriteBytesResponse {
    pub ok: bool,
    pub path: String,
    pub bytes_written: u64,
    pub sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BashResponse {
    pub bash_env_version: u32,
    /// See [`exec::Termination`].
    pub termination: String,
    pub exit_code: i32,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u128,
    /// The timeout that was used.
    pub timeout_ms: u64,
    pub truncated: bool,
    pub stdout_dropped_bytes: u64,
    pub stderr_dropped_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub runtime_env: bool,
    pub bash_env_version: u32,
    pub ok: bool,
    pub version: String,
    pub workspace_root: String,
    pub skills_root: String,
    pub bash_sandbox: String,
    pub bash_sandbox_configured: String,
    pub bash_sandbox_landlock_policy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_sandbox_fallback_reason: Option<String>,
    pub bash_sandbox_landlock_abi: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_sandbox_landlock_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_sandbox_loopback_error: Option<String>,
    pub bash_sandbox_ptrace_blocked: bool,
    pub bash_enabled: bool,
    pub bash_ready: bool,
    /// Kind of failure that made bash unavailable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_failure: Option<&'static str>,
    /// Unix time of that failure in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bash_failed_at: Option<u64>,
    pub fetch_enabled: bool,
    pub fetch_ready: bool,
    pub supervisor_dumpable: bool,
    pub policy_version: String,
    /// Trace records that were lost. They do not affect `ok`.
    pub trace_write_failures: u64,
    pub readiness_error: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResetResponse {
    pub ok: bool,
    pub namespace_hash: String,
    pub removed: bool,
}

pub fn app(state: AppState) -> Router {
    http::app(state)
}

pub(crate) fn hash(value: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(value.as_bytes());
    hex_string(&hasher.finalize())
}

pub(crate) fn hex_string(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn default_cwd() -> String {
    "/workspace".to_string()
}
