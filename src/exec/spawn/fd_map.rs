use super::super::{COMMAND_CONTROL_FD, EXEC_CONFIG_FD, EXEC_STATUS_FD};
use std::io;

/// Copies the config, control and status descriptors to the numbers at which the exec helper
/// expects them.
///
/// # Safety
///
/// Must only be called in a child between `fork` and `exec`. The descriptors must have
/// `FD_CLOEXEC`, because this function leaves it to `exec`, or to the exit of the child after an
/// error, to close them.
///
/// Because the child may be forked from a multi-threaded process, this function must only make
/// async-signal-safe calls: no allocation, no locks, no logging, no panics.
pub unsafe fn install_exec_fds(config: i32, control: i32, status: i32) -> io::Result<()> {
    let mut descriptors = [config, control, status];
    // A source can have the number of another one's target, so all of them move out of the way
    // before a target is replaced.
    for descriptor in &mut descriptors {
        *descriptor =
            check(unsafe { libc::fcntl(*descriptor, libc::F_DUPFD_CLOEXEC, EXEC_STATUS_FD + 1) })?;
    }
    let targets = [EXEC_CONFIG_FD, COMMAND_CONTROL_FD, EXEC_STATUS_FD];
    for (descriptor, target) in descriptors.into_iter().zip(targets) {
        // The target does not get FD_CLOEXEC.
        check(unsafe { libc::dup2(descriptor, target) })?;
    }
    Ok(())
}

fn check(result: i32) -> io::Result<i32> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}
