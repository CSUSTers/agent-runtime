use super::*;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RlimitSpec {
    pub nproc: u64,
    pub nofile: u64,
    pub fsize_bytes: u64,
    pub core_bytes: u64,
}

impl RlimitSpec {
    pub fn approved_defaults() -> Self {
        Self {
            nproc: 480,
            nofile: 256,
            fsize_bytes: 64 * 1024 * 1024,
            core_bytes: 0,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DotenvMaskKind {
    File,
    Directory,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DotenvMaskSpec {
    pub relative_path: String,
    pub kind: DotenvMaskKind,
}

/// A file or directory of the host that the operator shows to all commands.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadonlyPath {
    pub host: PathBuf,
    pub sandbox: PathBuf,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NamespaceSandboxSpec {
    pub workspace_root_host: PathBuf,
    pub namespace_storage_key: String,
    pub command_id: String,
    pub workspace_host: PathBuf,
    pub skills_host: Option<PathBuf>,
    pub skills_dotenv_masks: Vec<DotenvMaskSpec>,
    pub readonly_paths: Vec<ReadonlyPath>,
    pub landlock: crate::config::LandlockPolicy,
}

/// The files of the host that a command in proot needs.
#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostPaths {
    pub writable: Vec<PathBuf>,
    pub readonly: Vec<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecSandboxSpec {
    Proot {
        landlock: crate::config::LandlockPolicy,
        files: HostPaths,
    },
    Namespace(NamespaceSandboxSpec),
}

impl Default for ExecSandboxSpec {
    fn default() -> Self {
        Self::Proot {
            landlock: crate::config::LandlockPolicy::Off,
            files: Default::default(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecSpec {
    #[serde(default)]
    pub sandbox: ExecSandboxSpec,
    pub cgroup_procs: PathBuf,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub rlimits: RlimitSpec,
}

impl ExecSpec {
    /// What the launcher reads. An error means that the request is not valid.
    pub(super) fn to_config(&self) -> Result<Vec<u8>, ExecError> {
        crate::runtime_env::validate_final_environment(&self.env)
            .map_err(|_| ExecError::new("runtime_env_invalid_environment"))?;
        let config =
            serde_json::to_vec(self).map_err(|_| ExecError::new("serialize exec spec failed"))?;
        if config.len() > MAX_EXEC_SPEC_BYTES {
            return Err(ExecError::too_large());
        }
        Ok(config)
    }
}

impl fmt::Debug for ExecSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ExecSpec")
            .field("arg_count", &self.args.len())
            .field("environment_count", &self.env.len())
            .field("rlimits", &self.rlimits)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecTarget {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

/// Which part of the output is kept.
#[derive(Clone)]
pub enum OutputMode {
    /// The start and the end of each stream, at most this number of bytes. It becomes a part of
    /// the [`CommandOutput`].
    Ends(usize),
    /// The latest output, which can be read while the command runs.
    Live(Arc<LiveOutput>),
}

#[derive(Clone)]
pub struct CommandOptions {
    pub timeout: Duration,
    pub output: OutputMode,
    /// Whether [`CommandHandle::take_stdin`] returns a pipe. Otherwise the command reads an empty
    /// input.
    pub stdin: bool,
    /// For commands that may run for a long time. The CPU budget does not count for them, and all
    /// of them together leave one slot free for others.
    pub background: bool,
}

impl CommandOptions {
    pub fn new(timeout: Duration, max_output_chars: usize) -> Self {
        Self {
            timeout,
            output: OutputMode::Ends(max_output_chars),
            stdin: false,
            background: false,
        }
    }

    pub(super) fn stdio(&self) -> Stdio {
        if self.stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        }
    }
}

/// How a command that has been started ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Termination {
    Exited(i32),
    /// A signal killed the main process. Unreliable with proot, which hides it.
    Signal(i32),
    OutOfMemory,
    Timeout,
    CpuBudget,
    /// The runtime shuts down, bash became unavailable, or the caller is gone.
    Canceled,
    /// The caller stopped a background command.
    Stopped,
    /// Nobody used a background command for a long time.
    IdleTimeout,
}

impl Termination {
    /// The name in responses, metrics and the trace.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exited(_) => "exited",
            Self::Signal(_) => "signal",
            Self::OutOfMemory => "oom",
            Self::Timeout => "timeout",
            Self::CpuBudget => "cpu_budget",
            Self::Canceled => "canceled",
            Self::Stopped => "stopped",
            Self::IdleTimeout => "idle_timeout",
        }
    }

    /// -1 if the command did not exit by itself, so that callers which know only this number see a
    /// failure.
    pub fn exit_code(self) -> i32 {
        match self {
            Self::Exited(code) => code,
            _ => -1,
        }
    }

    pub fn signal(self) -> Option<i32> {
        match self {
            Self::Signal(signal) => Some(signal),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct CommandOutput {
    pub termination: Termination,
    pub stdout: String,
    pub stderr: String,
    /// Bytes of the output that are missing in `stdout`.
    pub stdout_dropped_bytes: u64,
    pub stderr_dropped_bytes: u64,
    pub usage: CommandUsage,
    pub cgroup_name: String,
}

#[derive(Debug)]
pub struct ExecError {
    message: String,
    /// Set if the system refused something; otherwise the request itself is not valid.
    source: Option<io::Error>,
    too_large: bool,
}

impl ExecError {
    pub(super) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
            too_large: false,
        }
    }

    pub(super) fn too_large() -> Self {
        Self {
            too_large: true,
            ..Self::new(format!(
                "command, environment variables and the paths of .env files have more than {MAX_EXEC_SPEC_BYTES} bytes together"
            ))
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn io(operation: &str, error: io::Error) -> Self {
        Self {
            message: format!("{operation}: {error}"),
            source: Some(error),
            too_large: false,
        }
    }

    pub fn is_too_large(&self) -> bool {
        self.too_large
    }

    pub fn io_error(&self) -> Option<&io::Error> {
        self.source.as_ref()
    }
}

impl fmt::Display for ExecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ExecError {}

#[derive(Debug)]
pub enum SupervisorError {
    /// Commands cannot be isolated any more.
    Unavailable(String),
    /// The system has no processes, memory or file descriptors left right now.
    Busy(String),
    /// There is no space for the files of the sandbox.
    DiskFull(String),
    /// Too many commands run already. Shown to the caller.
    TooManyCommands(String),
    /// Shown to the caller.
    TooLarge(String),
    /// The working directory cannot be entered, for example because another command removed it.
    WorkingDirectory(io::Error),
    Spawn(String),
    Command(String),
    /// Processes of the command may still run.
    Cleanup(String),
}

impl SupervisorError {
    pub(super) fn with_detail(mut self, detail: &str) -> Self {
        const MAX_DETAIL_CHARS: usize = 1000;

        if let Self::Unavailable(message)
        | Self::Busy(message)
        | Self::DiskFull(message)
        | Self::Command(message) = &mut self
            && !detail.trim().is_empty()
        {
            message.push_str("; ");
            message.extend(detail.trim().chars().take(MAX_DETAIL_CHARS));
        }
        self
    }
}

impl fmt::Display for SupervisorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(message)
            | Self::Busy(message)
            | Self::DiskFull(message)
            | Self::TooManyCommands(message)
            | Self::TooLarge(message)
            | Self::Spawn(message)
            | Self::Command(message)
            | Self::Cleanup(message) => formatter.write_str(message),
            Self::WorkingDirectory(error) => {
                write!(formatter, "working directory is not available: {error}")
            }
        }
    }
}

impl std::error::Error for SupervisorError {}

impl From<ExecError> for SupervisorError {
    /// For errors that say nothing about the isolation of commands.
    fn from(error: ExecError) -> Self {
        if error.is_too_large() {
            Self::TooLarge(error.message)
        } else {
            Self::Spawn(error.message)
        }
    }
}

impl From<CgroupError> for SupervisorError {
    fn from(error: CgroupError) -> Self {
        Self::Unavailable(error.to_string())
    }
}
