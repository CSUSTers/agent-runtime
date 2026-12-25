use super::*;

mod cleanup;
mod output;

pub(crate) use cleanup::cleanup_directory;
pub(super) use cleanup::kill_process_group;
use output::{collect_output, join_collector};
use tokio_util::sync::CancellationToken;

enum CommandEnd {
    Exited(io::Result<ExitStatus>),
    /// The runtime ends the command for this reason.
    Stopped(Termination),
    Failed(SupervisorError),
}

pub(super) struct SuperviseCommand {
    pub(super) resources: CommandResources,
    pub(super) cgroup_name: String,
    pub(super) cancel: watch::Receiver<bool>,
    pub(super) started: oneshot::Sender<()>,
    pub(super) wall_timeout: Duration,
    /// Only enforced for commands in a cgroup, because it is read from `cpu.stat`.
    pub(super) cpu_budget: Option<Duration>,
    pub(super) startup_status: StartupStatus,
    pub(super) output: OutputMode,
    pub(super) health: BashHealth,
}

pub(super) async fn supervise_command(
    command: SuperviseCommand,
) -> Result<CommandOutput, SupervisorError> {
    let SuperviseCommand {
        mut resources,
        cgroup_name,
        mut cancel,
        started: target_started,
        wall_timeout,
        cpu_budget,
        mut startup_status,
        output,
        health,
    } = command;
    let child = resources
        .child
        .as_mut()
        .expect("the command has been started");
    let child_id = child.id();
    let stdout = child.stdout.take().expect("stdout is always piped");
    let stderr = child.stderr.take().expect("stderr is always piped");
    let ended = CancellationToken::new();
    let stdout_task = tokio::spawn(collect_output(
        stdout,
        OutputStream::Stdout,
        output.clone(),
        ended.clone(),
    ));
    let stderr_task = tokio::spawn(collect_output(
        stderr,
        OutputStream::Stderr,
        output.clone(),
        ended.clone(),
    ));
    let started = tokio::time::Instant::now();
    let wall_deadline = started + wall_timeout;
    let mut cpu_poll = tokio::time::interval_at(started + CPU_POLL_INTERVAL, CPU_POLL_INTERVAL);
    cpu_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let startup_timeout = startup_status.timeout;
    let startup_deadline = wall_timeout.min(startup_timeout);
    let mut payload = Vec::new();
    let startup = read_exec_status(&mut startup_status.pipe, &mut payload, startup_deadline).await;
    let has_started = matches!(startup, Ok(ExecStartupOutcome::TargetExecSucceeded));
    let end = if wall_timeout < startup_timeout
        && matches!(startup, Err(ExecStartupChannelError::Timeout))
    {
        CommandEnd::Stopped(Termination::Timeout)
    } else if let Some(error) = startup_failure(startup, resources.cgroup.as_ref(), &health) {
        CommandEnd::Failed(error)
    } else {
        let _ = target_started.send(());
        let cpu_check = resources.cgroup.as_ref().zip(cpu_budget);
        let mut child_wait = Box::pin(child.wait());
        loop {
            tokio::select! {
                biased;
                status = &mut child_wait => break CommandEnd::Exited(status),
                _ = cancel.wait_for(|canceled| *canceled) => {
                    break CommandEnd::Stopped(Termination::Canceled);
                }
                _ = tokio::time::sleep_until(wall_deadline) => {
                    break CommandEnd::Stopped(Termination::Timeout);
                }
                _ = cpu_poll.tick(), if cpu_check.is_some() => {
                    let (cgroup, cpu_budget) = cpu_check.expect("guarded by is_some");
                    match cgroup.cpu_usage() {
                        Ok(usage) if usage >= cpu_budget => {
                            break CommandEnd::Stopped(Termination::CpuBudget);
                        }
                        Ok(_) => {}
                        Err(error) => break CommandEnd::Failed(SupervisorError::Command(
                            format!("read command CPU usage failed: {error}"),
                        )),
                    }
                }
            }
        }
    };

    let mut out_of_memory = false;
    if matches!(end, CommandEnd::Exited(_)) {
        // Before the cgroup is removed.
        out_of_memory = resources.cgroup.as_ref().is_some_and(|cgroup| {
            cgroup.out_of_memory().unwrap_or_else(|error| {
                tracing::warn!(%error, "unknown whether the command ran out of memory");
                false
            })
        });
        resources.child = None;
        if resources.cgroup.is_none() {
            // Background processes of a test command. The id of the child may already belong to
            // another process, so nothing else may do this.
            kill_process_group(child_id);
        }
    }
    let finished = resources.finish(&health).await;
    ended.cancel();
    let (stdout, stderr) = tokio::join!(
        join_collector(stdout_task, "stdout"),
        join_collector(stderr_task, "stderr"),
    );
    let usage = finished.map_err(SupervisorError::Cleanup)?;
    let termination = match end {
        CommandEnd::Exited(_) if out_of_memory => Termination::OutOfMemory,
        CommandEnd::Exited(status) => {
            let status = status.map_err(|error| {
                SupervisorError::Command(format!("waiting for command failed: {error}"))
            })?;
            match (status.code(), signal(status)) {
                (None, Some(signal)) => Termination::Signal(signal),
                (code, _) => Termination::Exited(code.unwrap_or(-1)),
            }
        }
        CommandEnd::Stopped(termination) => termination,
        CommandEnd::Failed(error) if has_started => return Err(error),
        // Until the target runs, stderr belongs to the launcher.
        CommandEnd::Failed(mut error) => {
            let detail = match (&output, &stderr) {
                (OutputMode::Live(output), _) => output.text(),
                (_, Ok(stderr)) => stderr.text.clone(),
                (_, Err(_)) => String::new(),
            };
            // The launcher could go on until it was killed, which is after its deadline. Now nobody
            // writes to the pipe any more.
            let startup =
                read_exec_status(&mut startup_status.pipe, &mut payload, startup_timeout).await;
            if matches!(startup, Ok(ExecStartupOutcome::TargetExecSucceeded)) {
                error = SupervisorError::Command(format!("{error}, and the target may have run"));
            }
            return Err(error.with_detail(&detail));
        }
    };
    let (stdout, stderr) = if has_started {
        (stdout?, stderr?)
    } else {
        Default::default()
    };
    Ok(CommandOutput {
        termination,
        stdout: stdout.text,
        stderr: stderr.text,
        stdout_dropped_bytes: stdout.dropped_bytes,
        stderr_dropped_bytes: stderr.dropped_bytes,
        usage,
        cgroup_name,
    })
}

#[cfg(unix)]
fn signal(status: ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(&status)
}

#[cfg(not(unix))]
fn signal(_status: ExitStatus) -> Option<i32> {
    None
}

/// Decides what a failed start means. Only a failed isolation makes bash unavailable: a problem
/// with the request, a full disk or a temporary shortage says nothing about the next command.
fn startup_failure(
    startup: Result<ExecStartupOutcome, ExecStartupChannelError>,
    cgroup: Option<&CommandCgroup>,
    health: &BashHealth,
) -> Option<SupervisorError> {
    let detail = match startup {
        Ok(ExecStartupOutcome::TargetExecSucceeded) => return None,
        Ok(ExecStartupOutcome::HelperFailed(record)) => {
            let error = record.io_error();
            match (record.stage, error) {
                // The sandbox is built in a directory on the disk of the workspaces.
                (ExecInitStage::MountRoot, Some(error)) if is_disk_full(&error) => {
                    return Some(SupervisorError::DiskFull(record.to_string()));
                }
                (_, Some(error)) if is_shortage(&error) => {
                    return Some(SupervisorError::Busy(record.to_string()));
                }
                (ExecInitStage::WorkingDirectory, Some(error)) => {
                    return Some(SupervisorError::WorkingDirectory(error));
                }
                (ExecInitStage::TargetExec, _) => {
                    return Some(SupervisorError::Command(record.to_string()));
                }
                _ => record.to_string(),
            }
        }
        Err(error @ ExecStartupChannelError::Timeout) => {
            return Some(SupervisorError::Busy(error.to_string()));
        }
        Err(error @ ExecStartupChannelError::PrematureExit)
            if cgroup.is_some_and(|cgroup| cgroup.out_of_memory().unwrap_or(false)) =>
        {
            return Some(SupervisorError::Busy(format!("{error}: out of memory")));
        }
        Err(error) => error.to_string(),
    };
    health.latch_enforcement_failure(detail.as_str());
    Some(SupervisorError::Unavailable(detail))
}
