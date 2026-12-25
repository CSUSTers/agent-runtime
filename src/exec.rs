use crate::cgroup::{CgroupConfig, CgroupError, CommandIdentity};
#[cfg(any(test, target_os = "linux"))]
use crate::cgroup::{CgroupManager, CommandCgroup};
use crate::runtime_fetch_proxy::CommandLaunch;
#[cfg(target_os = "linux")]
use crate::sandbox;
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::io::Write as _;
#[cfg(test)]
use std::pin::Pin;
#[cfg(any(test, target_os = "linux"))]
use std::process::ExitStatus;
#[cfg(any(test, target_os = "linux"))]
use std::process::Stdio;
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
#[cfg(any(test, target_os = "linux"))]
use tokio::io::AsyncRead;
#[cfg(any(test, target_os = "linux"))]
use tokio::io::AsyncReadExt;
#[cfg(any(test, target_os = "linux"))]
use tokio::process::Command;
use tokio::{
    process::Child,
    process::ChildStdin,
    sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch},
    task::JoinHandle,
};
#[cfg(target_os = "linux")]
use zeroize::Zeroize;

mod characters;
mod health;
#[cfg(target_os = "linux")]
mod helper;
mod launch;
mod live_output;
mod model;
#[cfg(any(test, target_os = "linux"))]
mod resources;
mod spawn;
mod status;
mod status_reader;
#[cfg(any(test, target_os = "linux"))]
mod supervision;
#[cfg(any(test, target_os = "linux"))]
pub(crate) use supervision::cleanup_directory;
mod supervisor;

pub(crate) use characters::without_partial_end;
pub use health::BashHealth;
#[cfg(target_os = "linux")]
pub use helper::exec_from_config_fd;
pub use live_output::{LiveOutput, OutputStream};
pub(crate) use live_output::{NewOutput, OutputCursor};
pub use model::{
    CommandOptions, CommandOutput, DotenvMaskKind, DotenvMaskSpec, ExecError, ExecSandboxSpec,
    ExecSpec, ExecTarget, NamespaceSandboxSpec, OutputMode, ReadonlyPath, RlimitSpec,
    SupervisorError, Termination,
};
#[cfg(any(test, target_os = "linux"))]
use resources::{CommandResources, Leftovers};
#[cfg(target_os = "linux")]
pub use spawn::install_exec_fds;
#[cfg(target_os = "linux")]
use spawn::spawn_exec_helper_with_control_async;
#[cfg(any(test, target_os = "linux"))]
use spawn::validate_environment;
pub use spawn::{SpawnedExecHelper, spawn_exec_helper};
#[cfg(test)]
use spawn::{serialize_exec_spec, spawn_direct};
pub use status::{
    EXEC_NAMESPACE_STARTUP_TIMEOUT, EXEC_STARTUP_TIMEOUT, EXEC_STATUS_RECORD_BYTES, ExecInitStage,
    ExecStartupChannelError, ExecStartupOutcome, ExecStatusRecord, await_exec_status,
};
use status_reader::ExecStartupStatusReader;
pub use supervisor::{CommandHandle, CommandSupervisor};

/// The longest single argument that Linux accepts, without its NUL. Commands are one argument.
pub(crate) const MAX_COMMAND_BYTES: usize = 128 * 1024 - 1;
/// Enough for every usual command, or for all .env files that a sandbox can hide.
#[cfg(any(test, target_os = "linux"))]
const MAX_EXEC_SPEC_BYTES: usize = 512 * 1024;
const OUTPUT_READ_BUFFER_SIZE: usize = 8 * 1024;
#[cfg(any(test, target_os = "linux"))]
const CPU_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// The system can start the command later, when other work has ended.
#[cfg(target_os = "linux")]
fn is_shortage(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EAGAIN | libc::ENOMEM | libc::EMFILE | libc::ENFILE | libc::ETIMEDOUT)
    )
}

#[cfg(all(test, not(target_os = "linux")))]
fn is_shortage(_error: &io::Error) -> bool {
    false
}

pub const EXEC_CONFIG_FD: i32 = 3;
pub const COMMAND_CONTROL_FD: i32 = 4;
pub const EXEC_STATUS_FD: i32 = 5;
pub const EXEC_CONFIG_FLAG: &str = "--config-fd";

#[cfg(test)]
mod tests;
#[cfg(all(test, target_os = "linux"))]
mod tests_cleanup;
#[cfg(all(test, target_os = "linux"))]
mod tests_failure_kinds;
#[cfg(all(test, target_os = "linux"))]
mod tests_launch_failure;
