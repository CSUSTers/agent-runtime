#[cfg(target_os = "linux")]
use crate::sandbox;
use crate::{
    cgroup::{
        CgroupConfig, CgroupError, CgroupManager, CommandCgroup, CommandIdentity, CommandUsage,
    },
    runtime_fetch_proxy::CommandLaunch,
};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::io::Write as _;
use std::{
    fmt, io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, ChildStdin, Command},
    sync::{oneshot, watch},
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
mod resources;
mod slots;
#[cfg(target_os = "linux")]
mod spawn;
mod status;
mod supervision;
mod supervisor;

pub(crate) use characters::without_partial_end;
pub use health::BashHealth;
#[cfg(target_os = "linux")]
pub use helper::exec_from_config_fd;
pub use live_output::{LiveOutput, OutputStream};
pub(crate) use live_output::{NewOutput, OutputCursor};
pub use model::{
    CommandOptions, CommandOutput, DotenvMaskKind, DotenvMaskSpec, ExecError, ExecSandboxSpec,
    ExecSpec, ExecTarget, HostPaths, NamespaceSandboxSpec, OutputMode, ReadonlyPath, RlimitSpec,
    SupervisorError, Termination,
};
use resources::{CommandResources, Leftovers};
pub use slots::CommandSlot;
use slots::Slots;
#[cfg(target_os = "linux")]
pub use spawn::{SpawnedExecHelper, install_exec_fds, spawn_exec_helper};
pub use status::{
    EXEC_NAMESPACE_STARTUP_TIMEOUT, EXEC_STARTUP_TIMEOUT, EXEC_STATUS_RECORD_BYTES, ExecInitStage,
    ExecStartupChannelError, ExecStartupOutcome, ExecStatusRecord, await_exec_status,
};
use status::{StartupStatus, read_exec_status};
pub(crate) use supervision::cleanup_directory;
pub use supervisor::{CommandHandle, CommandSupervisor};

/// The longest single argument that Linux accepts, without its NUL. Commands are one argument.
pub(crate) const MAX_COMMAND_BYTES: usize = 128 * 1024 - 1;
/// Enough for every usual command, or for all .env files that a sandbox can hide.
const MAX_EXEC_SPEC_BYTES: usize = 512 * 1024;
const OUTPUT_READ_BUFFER_SIZE: usize = 8 * 1024;
const CPU_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// The system can start the command later, when other work has ended.
#[cfg(target_os = "linux")]
pub(crate) fn is_shortage(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::EAGAIN
                | libc::ENOMEM
                | libc::EMFILE
                | libc::ENFILE
                | libc::ETIMEDOUT
                // The limits for namespaces and cgroups. For files, see `is_disk_full`.
                | libc::ENOSPC
        )
    )
}

#[cfg(not(target_os = "linux"))]
fn is_shortage(_error: &io::Error) -> bool {
    false
}

/// Also if only the quota of the file system is used up.
pub(crate) fn is_disk_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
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
