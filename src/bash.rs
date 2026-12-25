use crate::{
    AppState, BashRequest, BashResponse, BashSandboxMode, ResolvedSandbox, RuntimeError,
    cgroup::CommandIdentity,
    config::LandlockPolicy,
    duration::parse_duration,
    error::ErrorCode,
    exec::{
        BashHealth, CommandHandle, CommandOptions, CommandOutput, CommandSlot, DotenvMaskKind,
        DotenvMaskSpec, ExecSandboxSpec, ExecTarget, HostPaths, MAX_COMMAND_BYTES, ReadonlyPath,
        SupervisorError, Termination, cleanup_directory, is_disk_full,
    },
    fetch_policy::{secret_header, valid_policy_name},
    fetch_protocol::FetchCredentials,
    identity::{Caller, RuntimeIdentity, command_jail_root},
    metrics,
    runtime_env::{self, SkillEnvLayer},
    runtime_fetch_proxy::RuntimeFetchProxy,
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
use tokio::sync::watch;

/// PATH_MAX, which includes the terminating NUL.
const MAX_CWD_BYTES: usize = 4096;
/// Encoded as JSON, they have to fit into one frame of the protocol of the broker.
const MAX_FETCH_CREDENTIALS_BYTES: usize = 8 * 1024;
const MAX_FETCH_CREDENTIALS: usize = 16;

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

/// Starts the command of `/v1/bash`.
pub(crate) async fn start_bash(
    state: &AppState,
    req: &BashRequest,
    runtime_identity: &RuntimeIdentity,
    canceled: watch::Receiver<bool>,
) -> Result<RequestCommand, RuntimeError> {
    let command_id = new_command_id()?;
    let options = CommandOptions::new(state.command_timeout, state.max_output_chars);
    start_command(state, req, runtime_identity, command_id, canceled, options).await
}

pub(crate) fn new_command_id() -> Result<String, RuntimeError> {
    crate::runtime_security::random_command_id()
        .map_err(|error| RuntimeError::internal("create command id failed", error))
}

/// A command of a request whose process has been created.
pub(crate) struct RequestCommand {
    pub(crate) handle: CommandHandle,
    pub(crate) started: Instant,
    pub(crate) timeout: Duration,
    /// The one that really applies.
    pub(crate) fetch_policy: String,
    _running: RunningCommand,
    _slot: CommandSlot,
}

impl RequestCommand {
    /// Waits until the command runs. `false` if it never will, or if it is canceled before that.
    pub(crate) async fn wait_until_started(&mut self, mut canceled: watch::Receiver<bool>) -> bool {
        tokio::select! {
            runs = self.handle.wait_until_started() => runs,
            _ = canceled.wait_for(|canceled| *canceled) => false,
        }
    }

    /// Returns after everything that the command used has been cleaned up.
    pub(crate) async fn wait(
        self,
        state: &AppState,
        canceled: watch::Receiver<bool>,
    ) -> Result<CommandOutput, RuntimeError> {
        self.handle
            .wait_or_caller_drop(canceled)
            .await
            .map_err(|error| supervisor_runtime_error(&state.bash_health, error))
    }

    /// Waits as well, and returns the answer of `/v1/bash`.
    pub(crate) async fn finish(
        mut self,
        state: &AppState,
        canceled: watch::Receiver<bool>,
    ) -> Result<BashResponse, RuntimeError> {
        let started = self.started;
        let timeout = self.timeout;
        let fetch_policy = self.fetch_policy.clone();
        let runs = self.wait_until_started(canceled.clone()).await;
        let output = self.wait(state, canceled).await;
        let termination = output.as_ref().ok().map(|output| output.termination);
        // The time can be over before the command runs.
        if runs || termination.is_some() {
            count_command(state, termination);
        }
        let output = output?;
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
            usage: output.usage,
            fetch_policy,
        })
    }
}

/// Counts how a command ended that has run, `None` if the runtime itself has failed.
pub(crate) fn count_command(state: &AppState, termination: Option<Termination>) {
    let result = termination.map_or("error", Termination::as_str);
    state.metrics.increment(&metrics::COMMANDS, &[result]);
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
    let (fetch_proxy, environment) = network_and_environment(state, req, runtime_identity)?;
    let fetch_policy = fetch_proxy.policy().to_string();
    if !state.bash_health.is_ready() {
        return Err(bash_unavailable(&state.bash_health).with_source(state.bash_health.reason()));
    }
    let supervisor = state.supervisor().ok_or_else(|| {
        RuntimeError::new(
            ErrorCode::BashUnavailable,
            "bash unavailable: cgroup v2 delegation is not ready",
        )
    })?;

    let slot = tokio::select! {
        slot = supervisor.command_slot(runtime_identity.namespace_key(), options.background) => {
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
        cleanup_directory(cleanup_dir.as_deref())
            .await
            .map_err(|error| RuntimeError::internal("cleanup canceled command failed", error))?;
        return Err(caller_gone());
    }
    let namespace = runtime_identity.namespace().to_string();
    let run_id = runtime_identity.run_id().to_string();
    let handle = supervisor
        .start_command_with_launch(
            identity,
            target,
            move || {
                let mut launch = fetch_proxy
                    .bind_command(&namespace, &run_id, command_id.clone(), timeout)
                    .map_err(|error| error.to_string())?;
                launch.environment = environment;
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
        fetch_policy,
        _running: running,
        _slot: slot,
    })
}

/// What a host program decides about a command, even if a model has written the command itself.
pub(crate) fn network_and_environment(
    state: &AppState,
    req: &BashRequest,
    runtime_identity: &RuntimeIdentity,
) -> Result<(RuntimeFetchProxy, Vec<(String, String)>), RuntimeError> {
    let caller = runtime_identity.caller();
    let is_global = |layer: &SkillEnvLayer| matches!(layer, SkillEnvLayer::RuntimeGlobal { .. });
    // These layers are secrets of the operator, and the command can print them.
    if matches!(caller, Caller::Namespace(_)) && req.skill_env.iter().any(is_global) {
        return Err(RuntimeError::new(
            ErrorCode::Forbidden,
            "a token for one namespace cannot use skill_env with the source runtime-global",
        ));
    }
    let mut fetch_proxy = fetch_proxy(state, caller, req.fetch_policy.as_deref())?;
    if let Some(credentials) = &req.fetch_credentials {
        check_fetch_credentials(credentials)?;
        fetch_proxy = fetch_proxy.with_credentials(credentials.clone());
    }
    let mut internal_environment = state.fetch_proxy.shell_environment();
    match state.sandbox().effective {
        BashSandboxMode::Namespace => fetch_proxy = fetch_proxy.with_tunnels(),
        BashSandboxMode::Proot => internal_environment.push(runtime_env::proot_variable()),
        _ => {}
    }
    let environment = runtime_env::resolve_environment(
        req.bash_env_version,
        &req.env,
        &req.skill_env,
        &state.skill_snapshot,
        internal_environment,
    )?;
    Ok((fetch_proxy, environment))
}

/// The proxy with the policy of a command.
pub(crate) fn fetch_proxy(
    state: &AppState,
    caller: &Caller,
    requested_policy: Option<&str>,
) -> Result<RuntimeFetchProxy, RuntimeError> {
    check_policy_name(requested_policy)?;
    let policy = caller.fetch_policy(requested_policy, state.fetch_proxy.policy())?;
    Ok(state.fetch_proxy.clone().with_policy(policy))
}

pub(crate) fn check_policy_name(name: Option<&str>) -> Result<(), RuntimeError> {
    if name.is_none_or(valid_policy_name) {
        return Ok(());
    }
    Err(RuntimeError::new(
        ErrorCode::InvalidArgument,
        "fetch_policy must consist of at most 64 letters, digits, '-', '_' or '.'",
    ))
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

fn check_fetch_credentials(credentials: &FetchCredentials) -> Result<(), RuntimeError> {
    let invalid = |message| Err(RuntimeError::new(ErrorCode::InvalidArgument, message));
    let bytes = credentials
        .iter()
        .map(|(name, value)| name.len() + value.expose_secret().len())
        .sum::<usize>();
    if credentials.len() > MAX_FETCH_CREDENTIALS || bytes > MAX_FETCH_CREDENTIALS_BYTES {
        return invalid(format!(
            "fetch_credentials can have at most {MAX_FETCH_CREDENTIALS} values, and at most \
             {MAX_FETCH_CREDENTIALS_BYTES} bytes including the names"
        ));
    }
    for (name, value) in credentials {
        if !valid_policy_name(name) {
            // The name is not repeated, it could be a value that was pasted by mistake.
            return invalid(
                "names in fetch_credentials must consist of at most 64 letters, digits, '-', '_' \
                 or '.'"
                    .to_string(),
            );
        }
        if secret_header(value.expose_secret().as_bytes()).is_none() {
            return invalid(format!(
                "the value of {name} in fetch_credentials is not a header value"
            ));
        }
    }
    Ok(())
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
            .map_err(|error| RuntimeError::internal("create cwd task failed", error))?
            .map_err(explain_full_disk)?;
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

fn supervisor_runtime_error(health: &BashHealth, error: SupervisorError) -> RuntimeError {
    let code = match &error {
        SupervisorError::TooLarge(_) => ErrorCode::CommandTooLarge,
        SupervisorError::Unavailable(_) => {
            return bash_unavailable(health).with_source(error);
        }
        SupervisorError::TooManyCommands(_) => ErrorCode::TooManyCommands,
        SupervisorError::Busy(_) => {
            return RuntimeError::new(
                ErrorCode::ResourcesExhausted,
                "command could not be started because of a temporary shortage of resources",
            )
            .with_source(error);
        }
        SupervisorError::DiskFull(_) => return disk_full(error),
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

/// The directories of a command are on the disk of the workspaces.
fn disk_full(source: impl ToString) -> RuntimeError {
    RuntimeError::new(
        ErrorCode::DiskFull,
        "command could not be started because the disk of the workspaces is full; delete files \
         with /v1/delete, or ask the operator for more space",
    )
    .with_source(source)
}

fn explain_full_disk(error: RuntimeError) -> RuntimeError {
    match error.code {
        ErrorCode::DiskFull => disk_full(error.message),
        _ => error,
    }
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
    match state.sandbox().effective {
        BashSandboxMode::Unavailable => Err(RuntimeError::new(
            ErrorCode::BashUnavailable,
            "bash sandbox unavailable",
        )),
        _ if cfg!(all(test, windows)) => Ok((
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
        BashSandboxMode::Namespace | BashSandboxMode::Proot => {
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
    let sandbox = state.sandbox().clone();
    let directory = jail_root.clone();

    let prepared = tokio::task::spawn_blocking(move || {
        let failed = |error: io::Error| {
            if is_disk_full(&error) {
                return disk_full(error);
            }
            RuntimeError::internal("create sandbox root failed", error)
        };
        open_workspace_namespace_nofollow(&workspace_root, &namespace_key, true)
            .map_err(explain_full_disk)?;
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
        let landlock = match sandbox.landlock_policy {
            LandlockPolicy::Auto if sandbox.landlock_error.is_some() => LandlockPolicy::Off,
            policy => policy,
        };
        #[cfg(target_os = "linux")]
        {
            crate::sandbox::namespace::ensure_anchored_jail_dir(
                &workspace_root,
                &namespace_key,
                &command_id,
            )
            .map_err(failed)?;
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
                    landlock,
                };
                return Ok((target, ExecSandboxSpec::Namespace(spec), Some(jail_root)));
            }
        }
        let (target, files) = prepare_proot_target_blocking(
            &jail_root,
            &workspace,
            skills_root.as_deref(),
            masks,
            &sandbox,
            command,
            virtual_cwd,
        )
        .map_err(failed)?;
        let sandbox = ExecSandboxSpec::Proot { landlock, files };
        Ok((target, sandbox, Some(jail_root)))
    })
    .await
    .map_err(|error| RuntimeError::internal("prepare sandbox task failed", error))?;
    // Nobody else would remove it before the next start.
    if prepared.is_err()
        && let Err(error) = cleanup_directory(Some(&directory)).await
    {
        tracing::warn!(%error, "the directory of a command that cannot start is still there");
    }
    prepared
}

fn prepare_proot_target_blocking(
    jail_root: &Path,
    workspace: &Path,
    skills_root: Option<&Path>,
    dotenv_masks: Vec<DotenvMaskSpec>,
    sandbox: &ResolvedSandbox,
    command: String,
    virtual_cwd: String,
) -> io::Result<(ExecTarget, HostPaths)> {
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
        std::fs::create_dir_all(jail_root.join(dir))?;
    }
    let dev_null = Path::new("/dev/null");
    create_mountpoint(jail_root, dev_null, dev_null)?;

    let mut target = ExecTarget {
        program: PathBuf::from("proot"),
        args: vec!["-r".to_string(), jail_root.to_string_lossy().into_owned()],
        cwd: PathBuf::from("/"),
    };
    if sandbox.proot_kill_on_exit {
        target.args.push("--kill-on-exit".to_string());
    }
    let mut files = HostPaths {
        // proot 5.1 always puts its loader into /tmp.
        writable: vec![jail_root.into(), workspace.into(), "/tmp".into()],
        readonly: Vec::new(),
    };
    for path in ["/bin", "/usr", "/lib", "/lib64"] {
        if Path::new(path).exists() {
            add_proot_bind_arg(&mut target, Path::new(path), path);
            files.readonly.push(path.into());
        }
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
        create_mountpoint(jail_root, &host, &sandbox)?;
        add_proot_bind_arg(&mut target, &host, &sandbox.to_string_lossy());
        files.readonly.push(host);
    }
    add_proot_bind_arg(&mut target, workspace, "/workspace");
    if let Some(skills_root) = skills_root {
        add_proot_bind_arg(&mut target, skills_root, "/skills");
        files.readonly.push(skills_root.into());
        let empty_dir = jail_root.join(".empty-dotenv-mask");
        for mask in dotenv_masks {
            let source = match mask.kind {
                DotenvMaskKind::File => dev_null,
                DotenvMaskKind::Directory => {
                    std::fs::create_dir_all(&empty_dir)?;
                    &empty_dir
                }
            };
            let guest_path = join_virtual_path("/skills", Path::new(&mask.relative_path));
            create_mountpoint(jail_root, source, Path::new(&guest_path))?;
            add_proot_bind_arg(&mut target, source, &guest_path);
        }
    }
    add_proot_bind_arg(&mut target, &jail_root.join("tmp"), "/tmp");
    add_proot_bind_arg(&mut target, dev_null, "/dev/null");
    target.args.extend([
        "-w".to_string(),
        virtual_cwd,
        "/bin/bash".to_string(),
        "-lc".to_string(),
        command,
    ]);
    Ok((target, files))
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
