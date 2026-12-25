use crate::{
    background::ExecLimits,
    cgroup::{CgroupMode, CgroupTopologyConfig, CommandLimits, ParentLimits},
    exec::{ReadonlyPath, RlimitSpec},
    fetch_limits,
    fetch_policy::{PUBLIC_POLICY, valid_policy_name},
    fetch_protocol::{FETCH_PROTOCOL_VERSION, SecretString},
    workspace_fs::WRITE_BYTES_HARD_MAX_BYTES,
};
use serde_json::json;
use std::{
    cell::RefCell, collections::BTreeSet, fmt, io, net::SocketAddr, path::PathBuf, time::Duration,
};

mod parse;
mod readonly_paths;

pub use parse::load_signing_key;
pub(crate) use parse::{
    bounded_duration, bounded_nonnegative_number, bounded_number, require_all,
    required_absolute_path, required_list, required_positive_number, required_string,
};
use parse::{
    optional_bool, optional_disableable_path, optional_path, optional_string,
    optional_supplied_path,
};

const DEFAULT_WORKSPACE_ROOT: &str = "workspaces";
const DEFAULT_SKILLS_ROOT: &str = "skills";
const DEFAULT_TRACE_PATH: &str = "logs/runtime-traces.jsonl";
const DEFAULT_LISTEN_ADDR: &str = "0.0.0.0:8080";
const DEFAULT_MAX_OUTPUT_CHARS: usize = 12_000;
const MAX_OUTPUT_CHARS_LIMIT: usize = 1024 * 1024;
const DEFAULT_MAX_JSON_BODY_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_TRACE_MAX_BYTES: u64 = 50 * 1024 * 1024;
const DEFAULT_TRACE_MAX_FILES: u32 = 5;
const DEFAULT_READ_BYTES_MAX_BYTES: u64 = 256 * 1024 * 1024;
const DEFAULT_TRANSFER_IDLE_TIMEOUT_SECS: u64 = 60;
const MIN_WORKSPACE_TTL_SECS: u64 = 600;
const MAX_WORKSPACE_TTL_SECS: u64 = 10 * 365 * 24 * 3600;
/// Later deadlines could overflow the clock.
const MAX_COMMAND_TIMEOUT_SECS: u64 = 24 * 60 * 60;
/// The kernel accepts no other values.
const MIN_CPU_TIME_US: u64 = 1000;
const MAX_CPU_PERIOD_US: u64 = 1_000_000;
const MAX_CONCURRENT_COMMANDS_LIMIT: u64 = 1024;
const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 120;
const DEFAULT_COMMAND_QUEUE_SECS: u64 = 30;
const MAX_COMMAND_QUEUE_SECS: u64 = 600;
const MAX_EXECS: usize = 1024;
const MAX_EXEC_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_RECOVERY_ATTEMPTS: u32 = 6;
const MAX_RECOVERY_ATTEMPTS: u32 = 100;
const DEFAULT_MAX_CONNECTIONS: u32 = 1024;
const MAX_CONNECTIONS_LIMIT: u32 = 65_536;
/// Go clients close an idle connection after 90 seconds. This is longer, so that the runtime does
/// not close a connection while the client is about to use it.
const DEFAULT_HEADER_TIMEOUT_SECS: u64 = 120;
const MAX_HEADER_TIMEOUT_SECS: u64 = 3600;
const MAX_JSON_BODY_BYTES_LIMIT: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConfiguredSandboxMode {
    /// Falls back to proot, whose isolation is weaker.
    Auto,
    #[default]
    Namespace,
    Proot,
}

impl ConfiguredSandboxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Namespace => "namespace",
            Self::Proot => "proot",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandlockPolicy {
    #[default]
    Auto,
    Required,
    Off,
}

impl LandlockPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Required => "required",
            Self::Off => "off",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchClaimLimits {
    pub protocol_version: u16,
    pub policy_version: String,
    pub max_concurrency: u16,
    pub max_requests: u16,
    pub max_request_bytes: u64,
    pub max_response_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeFetchConfig {
    Disabled,
    Enabled {
        socket_path: PathBuf,
        hmac_key_file: PathBuf,
        limits: FetchClaimLimits,
        default_policy: String,
        require_for_readiness: bool,
    },
}

fn fetch_policy_name(get: &impl Fn(&str) -> Option<String>) -> Result<String, ConfigError> {
    let variable = "AGENT_RUNTIME_FETCH_DEFAULT_POLICY";
    let name = optional_string(get, variable, PUBLIC_POLICY)?;
    if valid_policy_name(&name) {
        return Ok(name);
    }
    Err(ConfigError::new(format!(
        "{variable} must consist of at most 64 letters, digits, '-', '_' or '.'"
    )))
}

/// Reads the environment and remembers which variables a program has asked for.
#[derive(Default)]
pub struct Environment {
    read: RefCell<BTreeSet<String>>,
}

impl Environment {
    pub fn get(&self, name: &str) -> Option<String> {
        self.read.borrow_mut().insert(name.to_string());
        std::env::var(name).ok()
    }

    /// Variables that look like settings, but have no effect: the name is wrong, or it belongs to
    /// something that is switched off. Kubernetes adds such names for a service, too, so this is
    /// only worth a warning.
    pub fn unused(&self) -> Vec<String> {
        let read = self.read.borrow();
        let mut unused = std::env::vars_os()
            .filter_map(|(name, _)| name.into_string().ok())
            .filter(|name| name.starts_with("AGENT_RUNTIME_") || name.starts_with("AGENT_FETCH_"))
            .filter(|name| !read.contains(name))
            .collect::<Vec<_>>();
        unused.sort();
        unused
    }
}

/// The only setting that the health check command needs.
pub fn listen_addr(get: impl Fn(&str) -> Option<String>) -> Result<SocketAddr, ConfigError> {
    optional_string(&get, "AGENT_RUNTIME_ADDR", DEFAULT_LISTEN_ADDR)?
        .parse()
        .map_err(|_| ConfigError::new("AGENT_RUNTIME_ADDR must be a socket address"))
}

#[derive(Debug)]
pub struct RuntimeConfig {
    pub listen_addr: SocketAddr,
    pub workspace_root: PathBuf,
    pub workspace_max_bytes: u64,
    pub namespace_max_bytes: u64,
    /// Workspaces that were not used for this time are deleted.
    pub workspace_ttl: Option<Duration>,
    pub skills_root: Option<PathBuf>,
    /// `None` when bash is disabled.
    pub cgroup: Option<CgroupMode>,
    pub allow_unlimited_parent: bool,
    pub command_limits: CommandLimits,
    /// By default as many processes as the parent cgroup allows all commands together.
    pub command_nproc: Option<u64>,
    pub command_nofile: u64,
    pub command_fsize_bytes: u64,
    pub bash_sandbox: ConfiguredSandboxMode,
    pub bash_landlock: LandlockPolicy,
    pub sandbox_readonly_paths: Vec<ReadonlyPath>,
    pub fetch: RuntimeFetchConfig,
    pub command_timeout: Duration,
    /// By default as many as the parent cgroup has room for.
    pub max_concurrent_commands: Option<u64>,
    pub max_commands_per_namespace: Option<u64>,
    /// How long a command waits for others to end before it is rejected.
    pub command_queue_timeout: Duration,
    pub exec_limits: ExecLimits,
    /// Attempts to make bash available again before the runtime exits; 0 means that it never does.
    pub bash_recovery_attempts: u32,
    pub max_connections: u32,
    pub header_timeout: Duration,
    pub allow_root: bool,
    pub auth_token: SecretString,
    pub admin_token: Option<SecretString>,
    pub max_output_chars: usize,
    pub max_json_body_bytes: usize,
    pub trace_jsonl_path: Option<PathBuf>,
    pub trace_max_bytes: u64,
    pub trace_max_files: u32,
    pub exec_helper: Option<PathBuf>,
    pub read_bytes_max_bytes: u64,
    pub transfer_idle_timeout: Duration,
}

impl RuntimeConfig {
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let defaults = CommandLimits::approved_defaults();
        let rlimit_defaults = RlimitSpec::approved_defaults();
        let listen_addr = listen_addr(&get)?;
        let workspace_root =
            optional_path(&get, "AGENT_RUNTIME_WORKSPACE_ROOT", DEFAULT_WORKSPACE_ROOT)?;
        let skills_root =
            optional_disableable_path(&get, "AGENT_RUNTIME_SKILLS_ROOT", DEFAULT_SKILLS_ROOT)?;
        let trace_jsonl_path =
            optional_disableable_path(&get, "AGENT_RUNTIME_TRACE_JSONL", DEFAULT_TRACE_PATH)?;
        let bash_enabled = optional_bool(&get, "AGENT_RUNTIME_BASH_ENABLED", true)?;
        let fetch_enabled = optional_bool(&get, "AGENT_RUNTIME_FETCH_ENABLED", false)?;
        if fetch_enabled && !bash_enabled {
            return Err(ConfigError::new(
                "AGENT_RUNTIME_FETCH_ENABLED=true needs AGENT_RUNTIME_BASH_ENABLED=true, because only commands can use fetch",
            ));
        }
        let delegated = bash_enabled && delegated_cgroup(&get)?;
        let mut required = vec!["AGENT_RUNTIME_TOKEN", "AGENT_RUNTIME_WORKSPACE_MAX_BYTES"];
        if bash_enabled && !delegated {
            required.extend([
                "AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT",
                "AGENT_RUNTIME_CGROUP_ROOT",
            ]);
        }
        if fetch_enabled {
            required.extend([
                "AGENT_FETCH_SOCKET",
                "AGENT_FETCH_HMAC_KEY_FILE",
                "AGENT_FETCH_POLICY_VERSION",
            ]);
        }
        require_all(&get, &required)?;
        let cgroup = match (bash_enabled, delegated) {
            (false, _) => None,
            (true, true) => Some(CgroupMode::Delegated),
            (true, false) => Some(CgroupMode::External(CgroupTopologyConfig {
                aggregate_root: required_absolute_path(
                    &get,
                    "AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT",
                )?,
                commands_root: required_absolute_path(&get, "AGENT_RUNTIME_CGROUP_ROOT")?,
            })),
        };
        let workspace_max_bytes =
            required_positive_number(&get, "AGENT_RUNTIME_WORKSPACE_MAX_BYTES")?;
        let namespace_max_bytes = bounded_number(
            &get,
            "AGENT_RUNTIME_NAMESPACE_MAX_BYTES",
            workspace_max_bytes,
            workspace_max_bytes,
        )?;
        let workspace_ttl_secs = bounded_nonnegative_number(
            &get,
            "AGENT_RUNTIME_WORKSPACE_TTL_SECS",
            0,
            MAX_WORKSPACE_TTL_SECS,
        )?;
        if (1..MIN_WORKSPACE_TTL_SECS).contains(&workspace_ttl_secs) {
            return Err(ConfigError::new(format!(
                "AGENT_RUNTIME_WORKSPACE_TTL_SECS must be 0 or at least {MIN_WORKSPACE_TTL_SECS}"
            )));
        }
        let auth_token = SecretString::new(required_string(&get, "AGENT_RUNTIME_TOKEN")?);
        let admin_token = get("AGENT_RUNTIME_ADMIN_TOKEN")
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty());
        if admin_token.as_deref() == Some(auth_token.expose_secret()) {
            return Err(ConfigError::new(
                "AGENT_RUNTIME_ADMIN_TOKEN must differ from AGENT_RUNTIME_TOKEN",
            ));
        }

        let (bash_sandbox, bash_landlock) = parse::sandbox_config(&get)?;
        if bash_sandbox == ConfiguredSandboxMode::Proot && bash_landlock == LandlockPolicy::Required
        {
            return Err(ConfigError::new(
                "AGENT_RUNTIME_BASH_SANDBOX=proot cannot enforce AGENT_RUNTIME_BASH_LANDLOCK=required",
            ));
        }

        let command_timeout = Duration::from_secs(bounded_number(
            &get,
            "AGENT_RUNTIME_COMMAND_TIMEOUT_SECS",
            DEFAULT_COMMAND_TIMEOUT_SECS,
            MAX_COMMAND_TIMEOUT_SECS,
        )?);
        // The limits without a maximum are compared with the parent cgroup when it is known.
        let mut command_limits = CommandLimits {
            pids_max: bounded_number(
                &get,
                "AGENT_RUNTIME_COMMAND_PIDS_MAX",
                defaults.pids_max,
                u64::MAX,
            )?,
            memory_max_bytes: bounded_number(
                &get,
                "AGENT_RUNTIME_COMMAND_MEMORY_MAX_BYTES",
                defaults.memory_max_bytes,
                u64::MAX,
            )?,
            memory_swap_max_bytes: bounded_nonnegative_number(
                &get,
                "AGENT_RUNTIME_COMMAND_MEMORY_SWAP_MAX_BYTES",
                defaults.memory_swap_max_bytes,
                u64::MAX,
            )?,
            cpu_quota_us: cpu_time(
                &get,
                "AGENT_RUNTIME_COMMAND_CPU_QUOTA_US",
                defaults.cpu_quota_us,
                u64::MAX,
            )?,
            cpu_period_us: cpu_time(
                &get,
                "AGENT_RUNTIME_COMMAND_CPU_PERIOD_US",
                defaults.cpu_period_us,
                MAX_CPU_PERIOD_US,
            )?,
            ..defaults
        };
        command_limits.cpu_budget =
            optional_number(&get, "AGENT_RUNTIME_COMMAND_CPU_BUDGET_SECS", u64::MAX)?.map_or_else(
                || command_limits.max_cpu_time(command_timeout),
                Duration::from_secs,
            );
        let fetch = if fetch_enabled {
            let limits = FetchClaimLimits {
                protocol_version: FETCH_PROTOCOL_VERSION,
                policy_version: required_string(&get, "AGENT_FETCH_POLICY_VERSION")?,
                max_concurrency: bounded_number(
                    &get,
                    "AGENT_RUNTIME_FETCH_MAX_CONCURRENCY",
                    fetch_limits::DEFAULT_CONCURRENCY,
                    fetch_limits::MAX_CONCURRENCY,
                )?,
                max_requests: bounded_number(
                    &get,
                    "AGENT_RUNTIME_FETCH_MAX_REQUESTS",
                    fetch_limits::DEFAULT_REQUESTS,
                    fetch_limits::MAX_REQUESTS,
                )?,
                max_request_bytes: bounded_number(
                    &get,
                    "AGENT_RUNTIME_FETCH_MAX_REQUEST_BYTES",
                    fetch_limits::DEFAULT_REQUEST_BYTES,
                    fetch_limits::MAX_REQUEST_BYTES,
                )?,
                max_response_bytes: bounded_number(
                    &get,
                    "AGENT_RUNTIME_FETCH_MAX_RESPONSE_BYTES",
                    fetch_limits::DEFAULT_RESPONSE_BYTES,
                    fetch_limits::MAX_RESPONSE_BYTES,
                )?,
            };
            RuntimeFetchConfig::Enabled {
                socket_path: required_absolute_path(&get, "AGENT_FETCH_SOCKET")?,
                hmac_key_file: required_absolute_path(&get, "AGENT_FETCH_HMAC_KEY_FILE")?,
                limits,
                default_policy: fetch_policy_name(&get)?,
                require_for_readiness: optional_bool(
                    &get,
                    "AGENT_RUNTIME_REQUIRE_FETCH_FOR_READINESS",
                    true,
                )?,
            }
        } else {
            RuntimeFetchConfig::Disabled
        };

        Ok(Self {
            listen_addr,
            workspace_root,
            workspace_max_bytes,
            namespace_max_bytes,
            workspace_ttl: (workspace_ttl_secs > 0)
                .then(|| Duration::from_secs(workspace_ttl_secs)),
            skills_root,
            cgroup,
            allow_unlimited_parent: optional_bool(
                &get,
                "AGENT_RUNTIME_CGROUP_ALLOW_UNLIMITED_PARENT",
                false,
            )?,
            command_limits,
            command_nproc: optional_number(&get, "AGENT_RUNTIME_COMMAND_NPROC", u64::MAX)?,
            command_nofile: bounded_number(
                &get,
                "AGENT_RUNTIME_COMMAND_NOFILE",
                rlimit_defaults.nofile,
                u64::MAX,
            )?,
            command_fsize_bytes: bounded_number(
                &get,
                "AGENT_RUNTIME_COMMAND_FSIZE_BYTES",
                rlimit_defaults.fsize_bytes,
                u64::MAX,
            )?,
            bash_sandbox,
            bash_landlock,
            sandbox_readonly_paths: readonly_paths::parse(
                &get("AGENT_RUNTIME_SANDBOX_READONLY_PATHS").unwrap_or_default(),
            )?,
            fetch,
            command_timeout,
            max_concurrent_commands: optional_number(
                &get,
                "AGENT_RUNTIME_MAX_CONCURRENT_COMMANDS",
                MAX_CONCURRENT_COMMANDS_LIMIT,
            )?,
            max_commands_per_namespace: optional_number(
                &get,
                "AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE",
                MAX_CONCURRENT_COMMANDS_LIMIT,
            )?,
            command_queue_timeout: Duration::from_secs(bounded_nonnegative_number(
                &get,
                "AGENT_RUNTIME_COMMAND_QUEUE_SECS",
                DEFAULT_COMMAND_QUEUE_SECS,
                MAX_COMMAND_QUEUE_SECS,
            )?),
            exec_limits: exec_limits(&get)?,
            bash_recovery_attempts: bounded_nonnegative_number(
                &get,
                "AGENT_RUNTIME_BASH_RECOVERY_ATTEMPTS",
                DEFAULT_RECOVERY_ATTEMPTS,
                MAX_RECOVERY_ATTEMPTS,
            )?,
            max_connections: bounded_number(
                &get,
                "AGENT_RUNTIME_MAX_CONNECTIONS",
                default_max_connections(),
                MAX_CONNECTIONS_LIMIT,
            )?,
            header_timeout: Duration::from_secs(bounded_number(
                &get,
                "AGENT_RUNTIME_HEADER_TIMEOUT_SECS",
                DEFAULT_HEADER_TIMEOUT_SECS,
                MAX_HEADER_TIMEOUT_SECS,
            )?),
            allow_root: optional_bool(&get, "AGENT_RUNTIME_ALLOW_ROOT", false)?,
            auth_token,
            admin_token: admin_token.map(SecretString::new),
            max_output_chars: bounded_number(
                &get,
                "AGENT_RUNTIME_MAX_OUTPUT_CHARS",
                DEFAULT_MAX_OUTPUT_CHARS,
                MAX_OUTPUT_CHARS_LIMIT,
            )?,
            max_json_body_bytes: bounded_number(
                &get,
                "AGENT_RUNTIME_MAX_JSON_BODY_BYTES",
                DEFAULT_MAX_JSON_BODY_BYTES,
                MAX_JSON_BODY_BYTES_LIMIT,
            )?,
            trace_jsonl_path,
            trace_max_bytes: bounded_nonnegative_number(
                &get,
                "AGENT_RUNTIME_TRACE_MAX_BYTES",
                DEFAULT_TRACE_MAX_BYTES,
                u64::MAX / 2,
            )?,
            trace_max_files: bounded_number(
                &get,
                "AGENT_RUNTIME_TRACE_MAX_FILES",
                DEFAULT_TRACE_MAX_FILES,
                100,
            )?,
            exec_helper: optional_supplied_path(&get, "AGENT_RUNTIME_EXEC_HELPER")?,
            read_bytes_max_bytes: bounded_number(
                &get,
                "AGENT_RUNTIME_READ_BYTES_MAX_BYTES",
                DEFAULT_READ_BYTES_MAX_BYTES,
                u64::MAX / 2,
            )?,
            transfer_idle_timeout: Duration::from_secs(bounded_number(
                &get,
                "AGENT_RUNTIME_TRANSFER_IDLE_TIMEOUT_SECS",
                DEFAULT_TRANSFER_IDLE_TIMEOUT_SECS,
                3600,
            )?),
        })
    }
}

impl RuntimeConfig {
    /// Creates the workspace root if necessary, and replaces the paths that commands see by their
    /// real paths. The operator may use symbolic links in them; everything below the workspace and
    /// skills root is opened without following any.
    pub fn resolve_roots(&mut self) -> Result<(), ConfigError> {
        let failed = |name: &str, path: &PathBuf, error: io::Error| {
            ConfigError::new(format!("{name} {}: {error}", path.display()))
        };
        self.workspace_root = std::fs::create_dir_all(&self.workspace_root)
            .and_then(|()| self.workspace_root.canonicalize())
            .map_err(|error| failed("workspace root", &self.workspace_root, error))?;
        if let Some(root) = &mut self.skills_root {
            *root = match root.canonicalize() {
                // The skills directory is optional.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    std::path::absolute(&*root)
                }
                result => result,
            }
            .map_err(|error| failed("skills root", root, error))?;
        }
        let mut private = vec![self.workspace_root.as_path()];
        // Commands may read the skills, but not their .env files.
        private.extend(self.skills_root.as_deref());
        private.extend(self.trace_jsonl_path.as_deref());
        if let RuntimeFetchConfig::Enabled {
            socket_path,
            hmac_key_file,
            ..
        } = &self.fetch
        {
            private.extend([socket_path.as_path(), hmac_key_file.as_path()]);
        }
        readonly_paths::resolve(&mut self.sandbox_readonly_paths, &private)
    }

    /// The answer of `/v1/capabilities`, without what is only known when bash works.
    pub fn capabilities(&self) -> serde_json::Value {
        let mut capabilities = json!({
            "version": env!("CARGO_PKG_VERSION"),
            "max_output_chars": self.max_output_chars,
            "files": {
                "max_json_body_bytes": self.max_json_body_bytes,
                "max_read_bytes": self.read_bytes_max_bytes,
                "max_write_bytes": WRITE_BYTES_HARD_MAX_BYTES,
            },
        });
        if self.namespace_max_bytes < self.workspace_max_bytes {
            capabilities["files"]["namespace_max_bytes"] = json!(self.namespace_max_bytes);
        }
        if self.cgroup.is_some() {
            capabilities["commands"] = json!({
                "timeout_ms": self.command_timeout.as_millis(),
                "queue_ms": self.command_queue_timeout.as_millis(),
                "memory_bytes": self.command_limits.memory_max_bytes,
                "processes": self.command_limits.pids_max,
            });
            if let Some(max) = self.max_commands_per_namespace {
                capabilities["commands"]["max_per_namespace"] = json!(max);
            }
            capabilities["exec"] = json!({
                "timeout_ms": self.exec_limits.timeout.as_millis(),
                "max_per_namespace": self.exec_limits.max_per_namespace,
                "output_bytes": self.exec_limits.output_bytes,
                "retention_ms": self.exec_limits.retention.as_millis(),
            });
            if let Some(idle_timeout) = self.exec_limits.idle_timeout {
                capabilities["exec"]["idle_timeout_ms"] = json!(idle_timeout.as_millis());
            }
        }
        if let RuntimeFetchConfig::Enabled { default_policy, .. } = &self.fetch {
            capabilities["fetch"] = json!({ "default_policy": default_policy });
        }
        capabilities
    }

    pub fn rlimits(&self, parent: &ParentLimits) -> RlimitSpec {
        // Without special rights a process cannot raise a limit that it has inherited.
        #[cfg(unix)]
        let inherited = rustix::process::getrlimit(rustix::process::Resource::Nproc)
            .maximum
            .unwrap_or(u64::MAX);
        #[cfg(not(unix))]
        let inherited = u64::MAX;
        RlimitSpec {
            nproc: self
                .command_nproc
                .unwrap_or_else(|| parent.command_pids().min(inherited)),
            nofile: self.command_nofile,
            fsize_bytes: self.command_fsize_bytes,
            core_bytes: 0,
        }
    }
}

fn delegated_cgroup(get: &impl Fn(&str) -> Option<String>) -> Result<bool, ConfigError> {
    let name = "AGENT_RUNTIME_CGROUP_MODE";
    match optional_string(get, name, "external")?.as_str() {
        "external" => Ok(false),
        "delegated" => Ok(true),
        _ => Err(ConfigError::new(format!(
            "{name} must be external or delegated"
        ))),
    }
}

fn exec_limits(get: &impl Fn(&str) -> Option<String>) -> Result<ExecLimits, ConfigError> {
    let defaults = ExecLimits::default();
    // Longer times could overflow the clock.
    let max_secs = MAX_COMMAND_TIMEOUT_SECS;
    let idle_secs = bounded_nonnegative_number(
        get,
        "AGENT_RUNTIME_EXEC_IDLE_SECS",
        defaults.idle_timeout.map_or(0, |idle| idle.as_secs()),
        max_secs,
    )?;
    Ok(ExecLimits {
        max_per_namespace: bounded_number(
            get,
            "AGENT_RUNTIME_EXEC_MAX_PER_NAMESPACE",
            defaults.max_per_namespace,
            MAX_EXECS,
        )?,
        timeout: Duration::from_secs(bounded_number(
            get,
            "AGENT_RUNTIME_EXEC_TIMEOUT_SECS",
            defaults.timeout.as_secs(),
            max_secs,
        )?),
        idle_timeout: (idle_secs > 0).then(|| Duration::from_secs(idle_secs)),
        output_bytes: bounded_number(
            get,
            "AGENT_RUNTIME_EXEC_OUTPUT_BYTES",
            defaults.output_bytes,
            MAX_EXEC_OUTPUT_BYTES,
        )?,
        retention: Duration::from_secs(bounded_number(
            get,
            "AGENT_RUNTIME_EXEC_RETENTION_SECS",
            defaults.retention.as_secs(),
            max_secs,
        )?),
        max_ended: bounded_number(
            get,
            "AGENT_RUNTIME_EXEC_MAX_ENDED",
            defaults.max_ended,
            MAX_EXECS,
        )?,
    })
}

fn optional_number(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    maximum: u64,
) -> Result<Option<u64>, ConfigError> {
    get(name)
        .map(|_| bounded_number(get, name, 1, maximum))
        .transpose()
}

fn cpu_time(
    get: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: u64,
    maximum: u64,
) -> Result<u64, ConfigError> {
    let value = bounded_number(get, name, default, u64::MAX)?;
    if !(MIN_CPU_TIME_US..=maximum).contains(&value) {
        return Err(ConfigError::new(format!(
            "{name} must be between {MIN_CPU_TIME_US} and {maximum}, because the kernel accepts no other values"
        )));
    }
    Ok(value)
}

/// At most half of the file descriptors. Commands and files need the others.
fn default_max_connections() -> u32 {
    #[cfg(unix)]
    let descriptors = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
    #[cfg(not(unix))]
    let descriptors = None::<u64>;
    descriptors
        .and_then(|descriptors| u32::try_from(descriptors / 2).ok())
        .map_or(DEFAULT_MAX_CONNECTIONS, |half| {
            half.clamp(1, DEFAULT_MAX_CONNECTIONS)
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    message: String,
}

impl ConfigError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}
