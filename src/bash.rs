use crate::{
    AppState, BashRequest, BashResponse, BashSandboxMode, ResolvedSandbox, RuntimeError,
    cgroup::CommandIdentity,
    duration::parse_duration,
    error::ErrorCode,
    exec::{
        BashHealth, CommandHandle, CommandOptions, CommandOutput, DotenvMaskKind, DotenvMaskSpec,
        ExecSandboxSpec, ExecTarget, MAX_COMMAND_BYTES, ReadonlyPath, SupervisorError,
    },
    identity::{RuntimeIdentity, command_jail_root},
    metrics,
    namespace_gate::NamespaceLease,
    runtime_env,
    sandbox::ETC_PATHS,
    skills::hidden_paths,
    workspace_budget::RunningCommand,
    workspace_fs::{
        VirtualTarget, join_virtual_path, namespace_workspace, open_skills_dir_nofollow,
        open_workspace_dir_nofollow, open_workspace_namespace_nofollow, reject_skills_dotenv,
        resolve_virtual_target, workspace_host_path, workspace_relative_path,
    },
};
use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, watch};

/// PATH_MAX, which includes the terminating NUL.
const MAX_CWD_BYTES: usize = 4096;

/// Cancels a command when the request that waits for it is dropped, because its client has closed
/// the connection.
pub(crate) struct CancelOnDrop(Option<watch::Sender<bool>>);

impl CancelOnDrop {
    pub(crate) fn new(cancel: watch::Sender<bool>) -> Self {
        Self(Some(cancel))
    }

    pub(crate) fn disarm(&mut self) {
        self.0.take();
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel.send_replace(true);
        }
    }
}

pub(crate) async fn run_bash(
    state: &AppState,
    req: &BashRequest,
    runtime_identity: &RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<BashResponse, RuntimeError> {
    let (cancel, canceled) = watch::channel(false);
    let mut caller = CancelOnDrop::new(cancel);
    let owner = tokio::spawn(run_bash_owner(
        state.clone(),
        req.clone(),
        runtime_identity.clone(),
        use_lease,
        canceled,
    ));
    let result = owner
        .await
        .map_err(|error| RuntimeError::internal("bash command owner failed", error))?;
    caller.disarm();
    result
}

async fn run_bash_owner(
    state: AppState,
    req: BashRequest,
    runtime_identity: RuntimeIdentity,
    use_lease: NamespaceLease,
    canceled: watch::Receiver<bool>,
) -> Result<BashResponse, RuntimeError> {
    let _use_lease = use_lease;
    let command_id = new_command_id(&state)?;
    let options = CommandOptions::new(state.command_timeout, state.max_output_chars);
    let command = start_command(
        &state,
        &req,
        &runtime_identity,
        command_id,
        canceled.clone(),
        options,
    )
    .await?;
    let started = command.started;
    let timeout = command.timeout;
    let output = command.wait(&state, canceled).await?;
    Ok(BashResponse {
        bash_env_version: runtime_env::BASH_ENV_VERSION,
        termination: output.termination.as_str().to_string(),
        exit_code: output.termination.exit_code(),
        signal: output.termination.signal(),
        stdout: output.stdout,
        stderr: output.stderr,
        duration_ms: started.elapsed().as_millis(),
        timeout_ms: timeout.as_millis() as u64,
        truncated: output.stdout_dropped_bytes > 0 || output.stderr_dropped_bytes > 0,
        stdout_dropped_bytes: output.stdout_dropped_bytes,
        stderr_dropped_bytes: output.stderr_dropped_bytes,
    })
}

pub(crate) fn new_command_id(state: &AppState) -> Result<String, RuntimeError> {
    state
        .fetch_proxy
        .new_command_id()
        .map_err(|error| RuntimeError::internal("create command id failed", error))
}

/// A command of a request whose process has been created.
pub(crate) struct RequestCommand {
    pub(crate) handle: CommandHandle,
    pub(crate) started: Instant,
    pub(crate) timeout: Duration,
    _running: RunningCommand,
    _slot: OwnedSemaphorePermit,
}

impl RequestCommand {
    /// Returns after everything that the command used has been cleaned up.
    pub(crate) async fn wait(
        self,
        state: &AppState,
        canceled: watch::Receiver<bool>,
    ) -> Result<CommandOutput, RuntimeError> {
        let result = self.handle.wait_or_caller_drop(canceled).await;
        let ending = match &result {
            Ok(output) => output.termination.as_str(),
            Err(_) => "error",
        };
        state.metrics.increment(&metrics::COMMANDS, &[ending]);
        result.map_err(|error| supervisor_runtime_error(&state.bash_health, error))
    }
}

/// Starts the command of `/v1/bash` or `/v1/exec`. The caller keeps the namespace in use until the
/// command has ended. The timeout in `options` is the longest one that the request may ask for.
pub(crate) async fn start_command(
    state: &AppState,
    req: &BashRequest,
    runtime_identity: &RuntimeIdentity,
    command_id: String,
    mut canceled: watch::Receiver<bool>,
    mut options: CommandOptions,
) -> Result<RequestCommand, RuntimeError> {
    if state.bash_health.is_disabled() {
        return Err(RuntimeError::new(
            ErrorCode::BashDisabled,
            state.bash_health.reason(),
        ));
    }
    if *canceled.borrow() {
        return Err(caller_gone());
    }
    if req.command.trim().is_empty() {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "command is empty",
        ));
    }
    if req.command.contains('\0') {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "command contains a NUL character",
        ));
    }
    if req.command.len() > MAX_COMMAND_BYTES {
        return Err(RuntimeError::new(
            ErrorCode::CommandTooLarge,
            format!(
                "command has {} bytes, but only {MAX_COMMAND_BYTES} are possible; write it to a file and execute that",
                req.command.len()
            ),
        ));
    }
    options.timeout = requested_timeout(req)?
        .unwrap_or(options.timeout)
        .min(options.timeout);
    let timeout = options.timeout;
    let environment = runtime_env::resolve_environment(
        req.bash_env_version,
        &req.env,
        &req.skill_env,
        &state.skill_snapshot,
        state.fetch_proxy.shell_environment(),
    )
    .map_err(RuntimeError::from)?;
    if !state.bash_health.is_ready() {
        return Err(bash_unavailable(&state.bash_health).with_source(state.bash_health.reason()));
    }
    let supervisor = state.command_supervisor.as_ref().ok_or_else(|| {
        RuntimeError::new(
            ErrorCode::BashUnavailable,
            "bash unavailable: cgroup v2 delegation is not ready",
        )
    })?;

    let slot = tokio::select! {
        slot = supervisor.command_slot() => {
            slot.map_err(|error| supervisor_runtime_error(&state.bash_health, error))?
        }
        _ = canceled.wait_for(|canceled| *canceled) => {
            return Err(caller_gone());
        }
    };

    // Dropped before the lease: a request that follows the command must see the namespace as
    // changed.
    let running = state
        .workspace_budget
        .command_started(runtime_identity.namespace_key());
    let (cwd, virtual_cwd) = prepare_bash_cwd(state, req, runtime_identity).await?;
    if *canceled.borrow() {
        return Err(caller_gone());
    }

    let started = Instant::now();
    let identity = CommandIdentity::new(
        runtime_identity.namespace(),
        runtime_identity.run_id(),
        &command_id,
    );
    let (target, sandbox, cleanup_dir) = shell_exec_target(
        state,
        runtime_identity,
        &command_id,
        &req.command,
        &cwd,
        &virtual_cwd,
    )
    .await?;
    if *canceled.borrow() {
        cleanup_unstarted_bash(cleanup_dir).await?;
        return Err(caller_gone());
    }
    let fetch_proxy = state.fetch_proxy.clone();
    let fetch_health = supervisor.health();
    let namespace = runtime_identity.namespace().to_string();
    let run_id = runtime_identity.run_id().to_string();
    let handle = supervisor
        .start_command_with_launch(
            identity,
            target,
            move || {
                let binding = fetch_proxy
                    .bind_command(
                        &namespace,
                        &run_id,
                        command_id.clone(),
                        timeout,
                        fetch_health,
                    )
                    .map_err(|error| error.to_string())?;
                let mut launch = binding
                    .into_launch(environment)
                    .map_err(|error| error.to_string())?;
                launch.sandbox = sandbox;
                Ok(launch)
            },
            options,
            cleanup_dir,
        )
        .await
        .map_err(|error| supervisor_runtime_error(&state.bash_health, error))?;
    Ok(RequestCommand {
        handle,
        started,
        timeout,
        _running: running,
        _slot: slot,
    })
}

/// Nobody receives this answer.
fn caller_gone() -> RuntimeError {
    RuntimeError::internal("the caller closed the connection", "")
}

/// `None` if the request leaves the timeout to the runtime.
fn requested_timeout(req: &BashRequest) -> Result<Option<Duration>, RuntimeError> {
    let invalid = |message| Err(RuntimeError::new(ErrorCode::InvalidArgument, message));
    let timeout = match (req.timeout.trim(), req.timeout_ms) {
        ("", None) => return Ok(None),
        ("", Some(milliseconds)) => Some(Duration::from_millis(milliseconds)),
        (timeout, None) => parse_duration(timeout),
        (_, Some(_)) => return invalid("timeout and timeout_ms cannot be used together"),
    };
    match timeout {
        Some(timeout) if timeout >= Duration::from_millis(1) => Ok(Some(timeout)),
        _ => {
            invalid("timeout must be positive and look like 30 (seconds), 500ms, 1.5s, 2m or 1h30m")
        }
    }
}

async fn prepare_bash_cwd(
    state: &AppState,
    req: &BashRequest,
    runtime_identity: &RuntimeIdentity,
) -> Result<(PathBuf, String), RuntimeError> {
    let target = resolve_virtual_target(state, &req.common, ".")?;
    let (VirtualTarget::Workspace(components) | VirtualTarget::Skills(components)) = &target;
    let relative = workspace_relative_path(components);
    // The kernel does not enter a longer path at once. Checked before any directory is created.
    if "/workspace/".len() + relative.as_os_str().len() >= MAX_CWD_BYTES {
        return Err(RuntimeError::new(ErrorCode::NameTooLong, "cwd is too long"));
    }
    match target {
        VirtualTarget::Workspace(components) => {
            let workspace_root = state.workspace_root.clone();
            let namespace_key = runtime_identity.namespace_key().to_string();
            let host_cwd = workspace_host_path(state, &namespace_key, &components);
            let virtual_cwd =
                join_virtual_path("/workspace", &workspace_relative_path(&components));
            tokio::task::spawn_blocking(move || {
                open_workspace_dir_nofollow(&workspace_root, &namespace_key, &components, true)
                    .map(|_| ())
            })
            .await
            .map_err(|error| RuntimeError::internal("create cwd task failed", error))??;
            Ok((host_cwd, virtual_cwd))
        }
        VirtualTarget::Skills(components) => {
            reject_skills_dotenv(&components)?;
            let skills_root = state.skills_root.clone().ok_or_else(|| {
                RuntimeError::new(ErrorCode::PathNotFound, "skills root is disabled")
            })?;
            let relative = workspace_relative_path(&components);
            let host_cwd = skills_root.join(&relative);
            let virtual_cwd = join_virtual_path("/skills", &relative);
            tokio::task::spawn_blocking(move || {
                open_skills_dir_nofollow(&skills_root, &components).map(|_| ())
            })
            .await
            .map_err(|error| RuntimeError::internal("check cwd task failed", error))??;
            Ok((host_cwd, virtual_cwd))
        }
    }
}

async fn cleanup_unstarted_bash(cleanup_dir: Option<PathBuf>) -> Result<(), RuntimeError> {
    cleanup_bash_directory(cleanup_dir.as_deref())
        .await
        .map_err(|error| RuntimeError::internal("cleanup canceled command failed", error))
}

async fn cleanup_bash_directory(directory: Option<&Path>) -> io::Result<()> {
    #[cfg(any(test, target_os = "linux"))]
    {
        crate::exec::cleanup_directory(directory).await
    }
    #[cfg(all(not(test), not(target_os = "linux")))]
    {
        let Some(directory) = directory else {
            return Ok(());
        };
        match tokio::fs::remove_dir_all(directory).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn supervisor_runtime_error(health: &BashHealth, error: SupervisorError) -> RuntimeError {
    let code = match &error {
        SupervisorError::TooLarge(_) => ErrorCode::CommandTooLarge,
        SupervisorError::Unavailable(_) => {
            return bash_unavailable(health).with_source(error);
        }
        SupervisorError::TooManyCommands => ErrorCode::TooManyCommands,
        SupervisorError::Busy(_) => {
            return RuntimeError::new(
                ErrorCode::ResourcesExhausted,
                "command could not be started because of a temporary shortage of resources",
            )
            .with_source(error);
        }
        SupervisorError::WorkingDirectory(source) => {
            let code = match source.kind() {
                io::ErrorKind::NotFound => ErrorCode::PathNotFound,
                io::ErrorKind::NotADirectory => ErrorCode::WrongFileType,
                io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
                _ => ErrorCode::Internal,
            };
            return RuntimeError::new(code, "working directory is not available")
                .with_source(source);
        }
        SupervisorError::Spawn(_) | SupervisorError::Command(_) | SupervisorError::Cleanup(_) => {
            return RuntimeError::internal("command failed", error);
        }
    };
    RuntimeError::new(code, error.to_string())
}

/// The full reason names host paths. It stays in the log and in `/v1/status`.
fn bash_unavailable(health: &BashHealth) -> RuntimeError {
    RuntimeError::new(
        ErrorCode::BashUnavailable,
        health.summary().unwrap_or("bash unavailable"),
    )
}

pub(crate) async fn shell_exec_target(
    state: &AppState,
    identity: &RuntimeIdentity,
    command_id: &str,
    command: &str,
    real_cwd: &Path,
    virtual_cwd: &str,
) -> Result<(ExecTarget, ExecSandboxSpec, Option<PathBuf>), RuntimeError> {
    match state.bash_sandbox.effective {
        BashSandboxMode::Unavailable => Err(RuntimeError::new(
            ErrorCode::BashUnavailable,
            "bash sandbox unavailable",
        )),
        #[cfg(not(target_os = "linux"))]
        BashSandboxMode::Namespace => Err(RuntimeError::new(
            ErrorCode::BashUnavailable,
            "namespace sandbox requires Linux",
        )),
        _ if cfg!(windows) => Ok((
            ExecTarget {
                program: PathBuf::from("cmd"),
                args: vec!["/C".to_string(), command.to_string()],
                cwd: real_cwd.to_path_buf(),
            },
            ExecSandboxSpec::default(),
            None,
        )),
        #[cfg(test)]
        BashSandboxMode::None => Ok((
            ExecTarget {
                program: PathBuf::from("bash"),
                args: vec!["-lc".to_string(), command.to_string()],
                cwd: real_cwd.to_path_buf(),
            },
            ExecSandboxSpec::default(),
            None,
        )),
        #[cfg(target_os = "linux")]
        BashSandboxMode::Namespace => {
            sandboxed_shell_command(state, identity, command_id, command, virtual_cwd).await
        }
        BashSandboxMode::Proot => {
            sandboxed_shell_command(state, identity, command_id, command, virtual_cwd).await
        }
    }
}

async fn sandboxed_shell_command(
    state: &AppState,
    identity: &RuntimeIdentity,
    command_id: &str,
    command: &str,
    virtual_cwd: &str,
) -> Result<(ExecTarget, ExecSandboxSpec, Option<PathBuf>), RuntimeError> {
    let jail_root = command_jail_root(&state.workspace_root, identity, command_id);
    let workspace_root = state.workspace_root.clone();
    let namespace_key = identity.namespace_key().to_string();
    let workspace = namespace_workspace(state, &namespace_key);
    let skills_root = state.skills_root.clone();
    let skill_snapshot = state.skill_snapshot.clone();
    let command = command.to_string();
    let virtual_cwd = virtual_cwd.to_string();
    #[cfg(target_os = "linux")]
    let command_id = command_id.to_string();
    let sandbox = state.bash_sandbox.clone();

    tokio::task::spawn_blocking(move || {
        open_workspace_namespace_nofollow(&workspace_root, &namespace_key, true)?;
        let skills_root = match skills_root {
            Some(root) => match std::fs::symlink_metadata(&root) {
                Ok(_) => Some(root),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(RuntimeError::internal("inspect skills root failed", error));
                }
            },
            None => None,
        };
        let masks = skills_root
            .as_deref()
            .map(|root| hidden_paths(root, &skill_snapshot))
            .transpose()?
            .unwrap_or_default();
        #[cfg(target_os = "linux")]
        {
            crate::sandbox::namespace::ensure_anchored_jail_dir(
                &workspace_root,
                &namespace_key,
                &command_id,
            )
            .map_err(|error| RuntimeError::internal("create sandbox root failed", error))?;
            if sandbox.effective == BashSandboxMode::Namespace {
                let target = ExecTarget {
                    program: "/bin/bash".into(),
                    args: vec!["-lc".into(), command],
                    cwd: virtual_cwd.into(),
                };
                let spec = crate::exec::NamespaceSandboxSpec {
                    workspace_root_host: workspace_root,
                    namespace_storage_key: namespace_key,
                    command_id,
                    workspace_host: workspace,
                    skills_host: skills_root,
                    skills_dotenv_masks: masks,
                    readonly_paths: sandbox.readonly_paths,
                    landlock: if sandbox.landlock_policy == crate::config::LandlockPolicy::Auto
                        && sandbox.landlock_error.is_some()
                    {
                        crate::config::LandlockPolicy::Off
                    } else {
                        sandbox.landlock_policy
                    },
                };
                return Ok((target, ExecSandboxSpec::Namespace(spec), Some(jail_root)));
            }
        }
        let target = prepare_proot_target_blocking(
            &jail_root,
            &workspace,
            skills_root.as_deref(),
            masks,
            &sandbox,
            command,
            virtual_cwd,
        )?;
        let sandbox = ExecSandboxSpec::Proot {
            landlock: sandbox.landlock_policy,
        };
        Ok((target, sandbox, Some(jail_root)))
    })
    .await
    .map_err(|error| RuntimeError::internal("prepare sandbox task failed", error))?
}

fn prepare_proot_target_blocking(
    jail_root: &Path,
    workspace: &Path,
    skills_root: Option<&Path>,
    dotenv_masks: Vec<DotenvMaskSpec>,
    sandbox: &ResolvedSandbox,
    command: String,
    virtual_cwd: String,
) -> Result<ExecTarget, RuntimeError> {
    for dir in [
        "bin",
        "usr",
        "lib",
        "lib64",
        "workspace",
        "skills",
        "tmp",
        "dev",
    ] {
        std::fs::create_dir_all(jail_root.join(dir))
            .map_err(|e| RuntimeError::internal("create sandbox root failed", e))?;
    }
    let jail_dev_null = jail_root.join("dev/null");
    if std::fs::symlink_metadata(&jail_dev_null).is_err() {
        std::fs::write(&jail_dev_null, b"")
            .map_err(|e| RuntimeError::internal("create sandbox null failed", e))?;
    }

    let mut target = ExecTarget {
        program: PathBuf::from("proot"),
        args: vec!["-r".to_string(), jail_root.to_string_lossy().into_owned()],
        cwd: PathBuf::from("/"),
    };
    if sandbox.proot_kill_on_exit {
        target.args.push("--kill-on-exit".to_string());
    }
    add_proot_bind_arg(&mut target, Path::new("/bin"), "/bin");
    add_proot_bind_arg(&mut target, Path::new("/usr"), "/usr");
    add_proot_bind_arg(&mut target, Path::new("/lib"), "/lib");
    if Path::new("/lib64").exists() {
        add_proot_bind_arg(&mut target, Path::new("/lib64"), "/lib64");
    }
    let etc = ETC_PATHS
        .map(|name| Path::new("/etc").join(name))
        .into_iter()
        .filter(|path| path.exists());
    let readonly_paths = sandbox.readonly_paths.iter().cloned();
    for ReadonlyPath { host, sandbox } in etc
        .map(|path| ReadonlyPath {
            host: path.clone(),
            sandbox: path,
        })
        .chain(readonly_paths)
    {
        create_mountpoint(jail_root, &host, &sandbox)
            .map_err(|e| RuntimeError::internal("create sandbox mountpoint failed", e))?;
        add_proot_bind_arg(&mut target, &host, &sandbox.to_string_lossy());
    }
    add_proot_bind_arg(&mut target, workspace, "/workspace");
    if let Some(skills_root) = skills_root {
        add_proot_bind_arg(&mut target, skills_root, "/skills");
        let empty_dir_mask = jail_root.join(".empty-dotenv-mask");
        let mut created_empty_dir = false;
        for mask in dotenv_masks {
            let guest_path = join_virtual_path("/skills", Path::new(&mask.relative_path));
            let mountpoint = jail_root.join("skills").join(&mask.relative_path);
            if mask.kind == DotenvMaskKind::Directory {
                if !created_empty_dir {
                    std::fs::create_dir_all(&empty_dir_mask)
                        .map_err(|e| RuntimeError::internal("create skill mask dir failed", e))?;
                    created_empty_dir = true;
                }
                std::fs::create_dir_all(&mountpoint).map_err(|e| {
                    RuntimeError::internal("create skill mask mountpoint failed", e)
                })?;
                add_proot_bind_arg(&mut target, &empty_dir_mask, &guest_path);
            } else if Path::new("/dev/null").exists() {
                if let Some(parent) = mountpoint.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        RuntimeError::internal("create skill mask parent failed", e)
                    })?;
                }
                if std::fs::symlink_metadata(&mountpoint).is_err() {
                    std::fs::write(&mountpoint, b"")
                        .map_err(|e| RuntimeError::internal("create skill mask file failed", e))?;
                }
                add_proot_bind_arg(&mut target, Path::new("/dev/null"), &guest_path);
            }
        }
    }
    add_proot_bind_arg(&mut target, &jail_root.join("tmp"), "/tmp");
    if Path::new("/dev/null").exists() {
        add_proot_bind_arg(&mut target, Path::new("/dev/null"), "/dev/null");
    }
    target.args.extend([
        "-w".to_string(),
        virtual_cwd,
        "/bin/bash".to_string(),
        "-lc".to_string(),
        command,
    ]);
    Ok(target)
}

fn create_mountpoint(jail_root: &Path, host: &Path, guest: &Path) -> io::Result<()> {
    let path = jail_root.join(guest.strip_prefix("/").map_err(io::Error::other)?);
    if host.is_dir() {
        return std::fs::create_dir_all(path);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, b"")
}

fn add_proot_bind_arg(target: &mut ExecTarget, host: &Path, guest: &str) {
    target
        .args
        .extend(["-b".to_string(), format!("{}:{guest}", host.display())]);
}
