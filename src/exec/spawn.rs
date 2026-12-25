use super::*;
use std::os::fd::{AsRawFd as _, OwnedFd};
use tokio::{io::AsyncWriteExt as _, net::unix::pipe};
use zeroize::Zeroizing;

mod fd_map;
pub use fd_map::install_exec_fds;

pub struct SpawnedExecHelper {
    pub child: Child,
    pub(super) status: StartupStatus,
}

impl SpawnedExecHelper {
    pub async fn wait_for_startup(
        &mut self,
    ) -> Result<ExecStartupOutcome, ExecStartupChannelError> {
        await_exec_status(&mut self.status.pipe, self.status.timeout).await
    }
}

/// Starts a command that has an empty input and cannot use `fetch`.
pub async fn spawn_exec_helper(
    binary: &Path,
    spec: &ExecSpec,
) -> Result<SpawnedExecHelper, ExecError> {
    let launch = CommandLaunch::unavailable(Vec::new())
        .map_err(|error| ExecError::new(error.to_string()))?;
    spawn_with_control(binary, spec, launch.control_source, Stdio::null()).await
}

/// The caller must run on a thread that lives as long as the command, so never on one for blocking
/// work: the kernel kills the monitor of a namespace sandbox when the thread that started it ends.
pub(super) async fn spawn_with_control(
    binary: &Path,
    spec: &ExecSpec,
    control: OwnedFd,
    stdin: Stdio,
) -> Result<SpawnedExecHelper, ExecError> {
    let payload = Zeroizing::new(spec.to_config()?);
    let (config_source, config) =
        io::pipe().map_err(|error| ExecError::io("create exec config pipe", error))?;
    let (status, status_source) =
        io::pipe().map_err(|error| ExecError::io("create exec status pipe", error))?;
    let [config_fd, control_fd, status_fd] = [
        config_source.as_raw_fd(),
        control.as_raw_fd(),
        status_source.as_raw_fd(),
    ];
    let mut command = Command::new(binary);
    command.args([EXEC_CONFIG_FLAG, &EXEC_CONFIG_FD.to_string()]);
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
        command.pre_exec(move || install_exec_fds(config_fd, control_fd, status_fd));
    }
    // Dropped after an error below, which kills it.
    let child = command
        .spawn()
        .map_err(|error| ExecError::io("spawn exec helper", error))?;
    // Otherwise nobody would notice that the helper has ended.
    drop((config_source, control, status_source));
    // Before the helper gets its config, because it can start the target from then on.
    let pipe = pipe::Receiver::from_owned_fd(status.into())
        .map_err(|error| ExecError::io("open exec status pipe", error))?;

    let timeout = match spec.sandbox {
        ExecSandboxSpec::Proot { .. } => EXEC_STARTUP_TIMEOUT,
        ExecSandboxSpec::Namespace(_) => EXEC_NAMESPACE_STARTUP_TIMEOUT,
    };
    // The pipe holds only a part of a long config until the helper reads it.
    let write = async {
        pipe::Sender::from_owned_fd(config.into())?
            .write_all(&payload)
            .await
    };
    match tokio::time::timeout(timeout, write).await {
        Ok(Ok(())) => {}
        // The helper has ended. Its status tells more.
        Ok(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe => {}
        Ok(Err(error)) => return Err(ExecError::io("write exec helper config", error)),
        Err(_) => {
            let error = io::Error::from_raw_os_error(libc::ETIMEDOUT);
            return Err(ExecError::io("write exec helper config", error));
        }
    }
    Ok(SpawnedExecHelper {
        child,
        status: StartupStatus {
            pipe: Box::pin(pipe),
            timeout,
        },
    })
}
