#[cfg(any(test, target_os = "linux"))]
use super::*;

mod api;
pub use api::{SpawnedExecHelper, spawn_exec_helper};
#[cfg(target_os = "linux")]
pub(in crate::exec) mod fd_map;
#[cfg(target_os = "linux")]
pub use fd_map::install_exec_fds;

#[cfg(test)]
pub(super) fn spawn_direct(
    target: ExecTarget,
    env: Vec<(String, String)>,
    stdin: Stdio,
) -> Result<Child, SupervisorError> {
    validate_environment(&env)?;
    let spec = ExecSpec {
        sandbox: ExecSandboxSpec::default(),
        cgroup_procs: PathBuf::new(),
        program: target.program,
        args: target.args,
        cwd: target.cwd,
        env,
        rlimits: RlimitSpec::approved_defaults(),
    };
    serialize_exec_spec(&spec)?;
    let mut command = Command::new(spec.program);
    command.args(spec.args);
    command.current_dir(spec.cwd);
    command.env_clear();
    command.envs(spec.env);
    command.stdin(stdin);
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(target_os = "linux")]
    {
        let filters = sandbox::build_untrusted_seccomp(sandbox::SeccompProfile::ProotCompat)
            .map_err(|error| SupervisorError::Spawn(error.to_string()))?;
        unsafe {
            command.pre_exec(move || {
                sandbox::set_no_new_privs()
                    .and_then(|()| sandbox::apply_untrusted_seccomp_filters(&filters))
                    .map_err(|error| io::Error::other(error.to_string()))
            });
        }
    }
    command
        .spawn()
        .map_err(|error| SupervisorError::Spawn(format!("command failed: {error}")))
}

#[cfg(target_os = "linux")]
pub(super) fn spawn_exec_helper_with_control(
    binary: &Path,
    spec: &ExecSpec,
    control_source: std::os::fd::OwnedFd,
) -> Result<SpawnedExecHelper, ExecError> {
    let spawned =
        spawn_exec_helper_with_control_inner(binary, spec, control_source, Stdio::null())?;
    finish_spawned_helper_blocking(spawned)
}

#[cfg(target_os = "linux")]
pub(super) async fn spawn_exec_helper_with_control_async(
    binary: &Path,
    spec: &ExecSpec,
    control_source: std::os::fd::OwnedFd,
    stdin: Stdio,
) -> Result<SpawnedExecHelper, ExecError> {
    let spawned = spawn_exec_helper_with_control_inner(binary, spec, control_source, stdin)?;
    finish_spawned_helper_async(spawned).await
}

#[cfg(target_os = "linux")]
struct StartedExecHelper {
    child: Child,
    startup_timeout: Duration,
    status_read: std::os::fd::OwnedFd,
    config: std::os::fd::OwnedFd,
    payload: zeroize::Zeroizing<Vec<u8>>,
}

#[cfg(target_os = "linux")]
fn spawn_exec_helper_with_control_inner(
    binary: &Path,
    spec: &ExecSpec,
    control_source: std::os::fd::OwnedFd,
    stdin: Stdio,
) -> Result<StartedExecHelper, ExecError> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    validate_environment(&spec.env)?;
    let payload = serialize_exec_spec(spec)?.into();
    let mut pipe_fds = [-1; 2];
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(ExecError::io(
            "create exec config pipe",
            io::Error::last_os_error(),
        ));
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(pipe_fds[1]) };
    let mut status_fds = [-1; 2];
    if unsafe { libc::pipe2(status_fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
        return Err(ExecError::io(
            "create exec status pipe",
            io::Error::last_os_error(),
        ));
    }
    let status_read = unsafe { OwnedFd::from_raw_fd(status_fds[0]) };
    let status_source = unsafe { OwnedFd::from_raw_fd(status_fds[1]) };
    let inherited_fd = read_fd.as_raw_fd();
    let inherited_control_fd = control_source.as_raw_fd();
    let inherited_status_fd = status_source.as_raw_fd();

    let mut command = Command::new(binary);
    command.args(helper_argv());
    command.env_clear();
    command.stdin(stdin);
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.kill_on_drop(true);
    command.process_group(0);
    // SAFETY: this closure runs between fork and exec in a multi-threaded process.
    // Another thread may have held the allocator lock, or any other lock, at the moment
    // of the fork. The closure and everything it calls must only make async-signal-safe
    // libc calls: no allocation, no locks, no logging, no panics.
    unsafe {
        command.pre_exec(move || {
            install_exec_fds(inherited_fd, inherited_control_fd, inherited_status_fd)
        });
    }
    let child = command
        .spawn()
        .map_err(|error| ExecError::io("spawn exec helper", error))?;
    // Otherwise nobody would notice that the helper has ended.
    drop(read_fd);
    drop(control_source);
    drop(status_source);
    Ok(StartedExecHelper {
        child,
        startup_timeout: match spec.sandbox {
            ExecSandboxSpec::Proot { .. } => EXEC_STARTUP_TIMEOUT,
            ExecSandboxSpec::Namespace(_) => EXEC_NAMESPACE_STARTUP_TIMEOUT,
        },
        status_read,
        config: write_fd,
        payload,
    })
}

#[cfg(target_os = "linux")]
fn finish_spawned_helper_blocking(
    started: StartedExecHelper,
) -> Result<SpawnedExecHelper, ExecError> {
    let written = std::fs::File::from(started.config).write_all(&started.payload);
    finish_spawned_helper(
        written,
        started.child,
        started.status_read,
        started.startup_timeout,
    )
}

#[cfg(target_os = "linux")]
async fn finish_spawned_helper_async(
    started: StartedExecHelper,
) -> Result<SpawnedExecHelper, ExecError> {
    use tokio::{io::AsyncWriteExt as _, net::unix::pipe};

    let write = async {
        pipe::Sender::from_owned_fd(started.config)?
            .write_all(&started.payload)
            .await
    };
    // The pipe holds only a part of a long config until the helper reads it.
    let written = tokio::time::timeout(started.startup_timeout, write)
        .await
        .unwrap_or_else(|_| Err(io::Error::from_raw_os_error(libc::ETIMEDOUT)));
    finish_spawned_helper(
        written,
        started.child,
        started.status_read,
        started.startup_timeout,
    )
}

/// Drops the child, which kills it, if the config could not be written.
#[cfg(target_os = "linux")]
fn finish_spawned_helper(
    written: io::Result<()>,
    child: Child,
    status_read: std::os::fd::OwnedFd,
    startup_timeout: Duration,
) -> Result<SpawnedExecHelper, ExecError> {
    match written {
        // The helper has ended. Its status tells more.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {}
        written => written.map_err(|error| ExecError::io("write exec helper config", error))?,
    }
    let status = ExecStartupStatusReader::from_descriptor(status_read, startup_timeout)
        .map_err(|error| ExecError::io("initialize exec helper status reader", error))?;
    Ok(SpawnedExecHelper { child, status })
}
#[cfg(target_os = "linux")]
fn helper_argv() -> [String; 2] {
    [EXEC_CONFIG_FLAG.to_string(), EXEC_CONFIG_FD.to_string()]
}

#[cfg(any(test, target_os = "linux"))]
pub(super) fn validate_environment(env: &[(String, String)]) -> Result<(), ExecError> {
    crate::runtime_env::validate_final_environment(env)
        .map_err(|_| ExecError::new("runtime_env_invalid_environment"))
}

#[cfg(any(test, target_os = "linux"))]
pub(super) fn serialize_exec_spec(spec: &ExecSpec) -> Result<Vec<u8>, ExecError> {
    let payload =
        serde_json::to_vec(spec).map_err(|_| ExecError::new("serialize exec spec failed"))?;
    if payload.len() > MAX_EXEC_SPEC_BYTES {
        return Err(ExecError::too_large());
    }
    Ok(payload)
}
