use crate::{
    AppState, BashRequest, BashResponse, BashSandboxMode, ResolvedSandbox, RuntimeError,
    cgroup::CommandIdentity,
    duration::parse_duration,
    error::ErrorCode,
    exec::{
        BashHealth, DotenvMaskKind, DotenvMaskSpec, ExecSandboxSpec, ExecTarget, MAX_COMMAND_BYTES,
        ReadonlyPath, SupervisorError,
    },
    identity::{RuntimeIdentity, command_jail_root},
    metrics,
    namespace_gate::NamespaceLease,
    runtime_env,
    sandbox::ETC_PATHS,
    workspace_fs::{
        VirtualTarget, is_dotenv_component, join_virtual_path, namespace_workspace,
        open_skills_dir_nofollow, open_skills_root_nofollow, open_workspace_dir_nofollow,
        open_workspace_namespace_nofollow, reject_skills_dotenv, resolve_virtual_target,
        workspace_host_path, workspace_relative_path,
    },
};
use cap_fs_ext::DirExt as _;
use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const MAX_SKILLS_DOTENV_SCAN_DEPTH: usize = 16;
/// PATH_MAX, which includes the terminating NUL.
const MAX_CWD_BYTES: usize = 4096;

struct BashCallerDrop {
    sender: Option<tokio::sync::watch::Sender<bool>>,
}

impl BashCallerDrop {
    fn disarm(&mut self) {
        self.sender.take();
    }
}

impl Drop for BashCallerDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            sender.send_replace(true);
        }
    }
}

pub(crate) async fn run_bash(
    state: &AppState,
    req: &BashRequest,
    runtime_identity: &RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<BashResponse, RuntimeError> {
    let (caller_drop_sender, caller_drop_receiver) = tokio::sync::watch::channel(false);
    let mut caller_drop = BashCallerDrop {
        sender: Some(caller_drop_sender),
    };
    let owner = tokio::spawn(run_bash_owner(
        state.clone(),
        req.clone(),
        runtime_identity.clone(),
        use_lease,
        caller_drop_receiver,
    ));
    let result = owner
        .await
        .map_err(|error| RuntimeError::internal("bash command owner failed", error))?;
    caller_drop.disarm();
    result
}

async fn run_bash_owner(
    state: AppState,
    req: BashRequest,
    runtime_identity: RuntimeIdentity,
    use_lease: NamespaceLease,
    mut caller_drop: tokio::sync::watch::Receiver<bool>,
) -> Result<BashResponse, RuntimeError> {
    let _use_lease = use_lease;
    if state.bash_health.is_disabled() {
        return Err(RuntimeError::new(
            ErrorCode::BashDisabled,
            state.bash_health.reason(),
        ));
    }
    if caller_dropped(&caller_drop) {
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
    let timeout_duration = requested_timeout(&req)?
        .unwrap_or(state.command_timeout)
        .min(state.command_timeout);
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

    let _slot = tokio::select! {
        slot = supervisor.command_slot() => {
            slot.map_err(|error| supervisor_runtime_error(&state.bash_health, error))?
        }
        _ = caller_drop.wait_for(|dropped| *dropped) => {
            return Err(caller_gone());
        }
    };

    let (cwd, virtual_cwd) = prepare_bash_cwd(&state, &req, &runtime_identity).await?;
    if caller_dropped(&caller_drop) {
        return Err(caller_gone());
    }

    let started = Instant::now();
    let command_id = state
        .fetch_proxy
        .new_command_id()
        .map_err(|error| RuntimeError::internal("create command id failed", error))?;
    let identity = CommandIdentity::new(
        runtime_identity.namespace(),
        runtime_identity.run_id(),
        &command_id,
    );
    let (target, sandbox, cleanup_dir) = shell_exec_target(
        &state,
        &runtime_identity,
        &command_id,
        &req.command,
        &cwd,
        &virtual_cwd,
    )
    .await?;
    if caller_dropped(&caller_drop) {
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
                        timeout_duration,
                        fetch_health,
                    )
                    .map_err(|error| error.to_string())?;
                let mut launch = binding
                    .into_launch(environment)
                    .map_err(|error| error.to_string())?;
                launch.sandbox = sandbox;
                Ok(launch)
            },
            timeout_duration,
            state.max_output_chars,
            cleanup_dir,
        )
        .await
        .map_err(|error| supervisor_runtime_error(&state.bash_health, error))?;
    let result = handle.wait_or_caller_drop(caller_drop).await;
    let ending = match &result {
        Ok(output) => output.termination.as_str(),
        Err(_) => "error",
    };
    state.metrics.increment(&metrics::COMMANDS, &[ending]);
    let output = result.map_err(|error| supervisor_runtime_error(&state.bash_health, error))?;
    Ok(BashResponse {
        bash_env_version: runtime_env::BASH_ENV_VERSION,
        termination: ending.to_string(),
        exit_code: output.termination.exit_code(),
        signal: output.termination.signal(),
        stdout: output.stdout,
        stderr: output.stderr,
        duration_ms: started.elapsed().as_millis(),
        timeout_ms: timeout_duration.as_millis() as u64,
        truncated: output.stdout_dropped_bytes > 0 || output.stderr_dropped_bytes > 0,
        stdout_dropped_bytes: output.stdout_dropped_bytes,
        stderr_dropped_bytes: output.stderr_dropped_bytes,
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

fn caller_dropped(caller_drop: &tokio::sync::watch::Receiver<bool>) -> bool {
    *caller_drop.borrow()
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
            .map(discover_skills_dotenv_paths)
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

/// Finds what the sandbox has to hide: everything named `.env`, and what a symbolic link with this
/// name points to. Other links are harmless, because they are resolved inside the sandbox.
fn discover_skills_dotenv_paths(skills_root: &Path) -> Result<Vec<DotenvMaskSpec>, RuntimeError> {
    let root = open_skills_root_nofollow(skills_root)?;
    let mut found = Vec::new();
    scan_for_dotenv(&root, &root, Path::new(""), 0, &mut found)?;
    found.sort_unstable_by(|a, b| a.relative_path.cmp(&b.relative_path));
    // Two links can have the same target, or a target that is hidden together with its directory.
    let mut masks = Vec::<DotenvMaskSpec>::new();
    for mask in found {
        let path = Path::new(&mask.relative_path);
        if !masks.iter().any(|m| path.starts_with(&m.relative_path)) {
            masks.push(mask);
        }
    }
    Ok(masks)
}

fn scan_for_dotenv(
    root: &cap_std::fs::Dir,
    dir: &cap_std::fs::Dir,
    rel: &Path,
    depth: usize,
    found: &mut Vec<DotenvMaskSpec>,
) -> Result<(), RuntimeError> {
    let invalid = |path: &Path, problem: &str| {
        RuntimeError::new(
            ErrorCode::SkillsInvalid,
            format!("{}: {problem}", join_virtual_path("/skills", path)),
        )
    };
    let failed = |error: io::Error| invalid(rel, "scan failed").with_source(error);
    for entry in dir.entries().map_err(failed)? {
        let entry = entry.map_err(failed)?;
        let file_type = entry.file_type().map_err(failed)?;
        let name = entry.file_name();
        let child = rel.join(&name);
        if is_dotenv_component(&name) && !rel.iter().any(is_dotenv_component) {
            let target = if file_type.is_symlink() {
                dotenv_link_target(root, &child).map_err(|error| {
                    invalid(&child, "the target of this link cannot be hidden").with_source(error)
                })?
            } else {
                Some((child.clone(), file_type))
            };
            if let Some((target, target_type)) = target {
                let kind = if target_type.is_dir() {
                    DotenvMaskKind::Directory
                } else if target_type.is_file() {
                    DotenvMaskKind::File
                } else {
                    return Err(invalid(&child, "neither a file nor a directory"));
                };
                let relative_path = target
                    .to_str()
                    .filter(|path| path.len() <= 1024)
                    .ok_or_else(|| invalid(&target, "invalid path"))?;
                if found.len() == 256 {
                    return Err(invalid(&child, "more than 256 .env files"));
                }
                found.push(DotenvMaskSpec {
                    relative_path: relative_path.to_string(),
                    kind,
                });
            }
        }
        if file_type.is_dir() {
            if depth == MAX_SKILLS_DOTENV_SCAN_DEPTH {
                return Err(invalid(&child, "more than 16 levels of directories"));
            }
            let subdir = dir.open_dir_nofollow(Path::new(&name)).map_err(failed)?;
            scan_for_dotenv(root, &subdir, &child, depth + 1, found)?;
        }
    }
    Ok(())
}

/// Resolves a link below the skills root; `None` if there is nothing to hide.
fn dotenv_link_target(
    root: &cap_std::fs::Dir,
    link: &Path,
) -> io::Result<Option<(PathBuf, cap_std::fs::FileType)>> {
    let target = match root.canonicalize(link) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // A link to a directory that contains it shows nothing new.
    if target == Path::new(".") || link.starts_with(&target) {
        return Ok(None);
    }
    let file_type = root.symlink_metadata(&target)?.file_type();
    Ok(Some((target, file_type)))
}
