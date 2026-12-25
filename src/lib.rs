// Commands only run on Linux. Elsewhere, much of the code has no caller.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use axum::Router;
use serde::{Deserialize, Serialize, de::IgnoredAny};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub mod audit;
pub mod background;
mod bash;
pub mod cgroup;
pub mod config;
mod connection;
mod duration;
pub mod error;
pub mod exec;
pub mod fetch_auth;
pub mod fetch_broker;
pub mod fetch_cli;
mod fetch_limits;
pub mod fetch_policy;
pub mod fetch_protocol;
pub mod healthcheck;
mod http;
pub mod identity;
mod jsonl_file;
pub mod metrics;
pub mod namespace_gate;
mod remove_tree;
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
mod tools;
pub mod trace;
pub mod workspace_budget;
mod workspace_fs;
pub mod workspace_sweep;
mod workspaces;

pub use error::RuntimeError;
pub use http::RuntimeAuth;
pub use workspace_fs::Trash;
pub use workspaces::{LastUse, expire_workspaces};

use background::BackgroundExecs;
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
    /// For `/v1/workspaces/*`. Without it these endpoints do not exist.
    pub admin_token: Option<fetch_protocol::SecretString>,
    pub max_output_chars: usize,
    /// Every JSON body is buffered in memory up to this size.
    pub max_json_body_bytes: usize,
    pub command_timeout: Duration,
    pub trace_sink: JsonlTraceSink,
    pub metrics: Arc<Metrics>,
    pub bash_sandbox: ResolvedSandbox,
    pub command_supervisor: Option<CommandSupervisor>,
    /// Takes the place of these two when bash could only be set up after the start.
    pub late_bash: Arc<OnceLock<(ResolvedSandbox, CommandSupervisor)>>,
    pub bash_health: BashHealth,
    /// See [`config::RuntimeConfig::capabilities`].
    pub capabilities: serde_json::Value,
    /// What commands find in their `PATH`. Known after bash has worked once.
    pub programs: Arc<OnceLock<Vec<&'static str>>>,
    pub fetch_proxy: RuntimeFetchProxy,
    pub require_fetch_for_readiness: bool,
    pub workspace_budget: WorkspaceBudget,
    pub namespace_gate: NamespaceGate,
    /// The most that one `/v1/read_bytes` request can return.
    pub read_bytes_max_bytes: u64,
    /// A request is aborted when no data of its body arrives for this time.
    pub transfer_idle_timeout: Duration,
    /// Aborts the uploads that are still running.
    pub shutdown: CancellationToken,
    pub trash: Trash,
    pub last_use: LastUse,
    /// Work that goes on after the client has disconnected. Wait for it before the process ends.
    pub background_tasks: TaskTracker,
    pub execs: BackgroundExecs,
}

impl AppState {
    pub fn sandbox(&self) -> &ResolvedSandbox {
        let late = self.late_bash.get();
        late.map_or(&self.bash_sandbox, |(sandbox, _)| sandbox)
    }

    /// `None` as long as bash could not be set up.
    pub fn supervisor(&self) -> Option<&CommandSupervisor> {
        let late = || self.late_bash.get().map(|(_, supervisor)| supervisor);
        self.command_supervisor.as_ref().or_else(late)
    }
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
    if landlock_policy != LandlockPolicy::Off {
        resolved.landlock_abi = probe.landlock_abi;
        resolved.landlock_error = probe.landlock_error;
    }
    match configured {
        ConfiguredSandboxMode::Proot => {}
        _ if probe.namespace_ok => {
            if landlock_policy == LandlockPolicy::Required && resolved.landlock_abi == 0 {
                return Err(resolved
                    .landlock_error
                    .unwrap_or_else(|| "Landlock unavailable".into()));
            }
            resolved.effective = BashSandboxMode::Namespace;
            resolved.ptrace_blocked = true;
            resolved.loopback_error = probe.loopback_error;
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
    /// Only optional with a token for one namespace.
    #[serde(default)]
    pub namespace: Option<String>,
    pub run_id: String,
    #[serde(default = "default_cwd")]
    pub cwd: String,
    /// Everything else in the body. Such a request is refused.
    #[serde(flatten)]
    pub unknown: BTreeMap<String, IgnoredAny>,
}

#[derive(Debug, Deserialize)]
pub struct ReadRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
    /// Counted from 1, or from the end when it is negative.
    #[serde(default)]
    pub start_line: Option<i64>,
    #[serde(default)]
    pub max_lines: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct ReadBytesRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub offset: Option<u64>,
    #[serde(default)]
    pub length: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct GrepRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub pattern: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ListRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct StatRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
    #[serde(default)]
    pub sha256: bool,
}

#[derive(Debug, Deserialize)]
pub struct DeleteRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
    #[serde(default)]
    pub recursive: bool,
}

#[derive(Debug, Deserialize)]
pub struct MoveRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Deserialize)]
pub struct WriteRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub expected_sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EditRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    pub path: String,
    #[serde(default)]
    pub patch: Option<String>,
    /// Instead of `patch`.
    #[serde(default)]
    pub old_string: Option<String>,
    #[serde(default)]
    pub new_string: Option<String>,
    #[serde(default)]
    pub replace_all: bool,
    #[serde(default)]
    pub expected_sha256: Option<String>,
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
    /// Which sites the command can reach with `fetch`. `none` means no site at all.
    #[serde(default)]
    pub fetch_policy: Option<String>,
    /// The broker adds them to requests of `fetch`. The command never sees them.
    #[serde(default)]
    pub fetch_credentials: Option<fetch_protocol::FetchCredentials>,
}

#[derive(Debug, Deserialize)]
pub struct ResetRequest {
    #[serde(flatten)]
    pub common: CommonRequest,
    /// Otherwise a running exec prevents the reset.
    #[serde(default)]
    pub stop_execs: bool,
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
    /// Of the whole file, only set by reads.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub size: Option<u64>,
    /// Only set when lines were requested.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub start_line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_line: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub line_truncated: bool,
    /// Only set when `old_string` was replaced.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub replacements: Option<usize>,
    /// Why a search is incomplete.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub truncated_by: Vec<scan::SearchLimit>,
    /// Of the new content, only set by writes and edits.
    #[serde(skip_serializing_if = "String::is_empty", default)]
    pub sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WriteBytesResponse {
    pub ok: bool,
    pub path: String,
    pub bytes_written: u64,
    pub sha256: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileType {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Debug, Serialize)]
pub struct FileInfo {
    pub path: String,
    #[serde(rename = "type")]
    pub file_type: FileType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub mtime_ms: i64,
    /// False when a request cannot name the file. Then `path` is only for people.
    #[serde(skip_serializing_if = "Clone::clone")]
    pub addressable: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct ListResponse {
    pub ok: bool,
    pub entries: Vec<FileInfo>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct StatResponse {
    pub ok: bool,
    pub exists: bool,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub file_type: Option<FileType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeleteResponse {
    pub ok: bool,
    pub removed: bool,
    pub bytes_freed: u64,
}

#[derive(Debug, Serialize)]
pub struct MoveResponse {
    pub ok: bool,
    pub replaced: bool,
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
    #[serde(flatten)]
    pub usage: cgroup::CommandUsage,
    /// The policy that really applied, `none` if fetch is disabled.
    #[serde(default)]
    pub fetch_policy: String,
}

#[derive(Debug, Serialize)]
pub struct StatusResponse {
    pub runtime_env: bool,
    pub bash_env_version: u32,
    pub ok: bool,
    pub version: String,
    pub workspace_root: String,
    pub skills_root: String,
    /// The other skills and all endpoints work, so these do not affect `ok`.
    pub skills_skipped: Vec<skills::SkippedSkill>,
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
    /// Limits of the broker that are lower than those of the runtime.
    pub fetch_warning: String,
    pub fetch_default_policy: String,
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
