//! Runs a harmless command exactly like a command of a request, at startup and to find out whether
//! bash works again after a failure.

use crate::{
    AppState, BashRequest, CommonRequest, bash::run_bash, exec::CommandSupervisor,
    identity::RuntimeIdentity, namespace_gate::NamespaceGate, sandbox::namespace,
};
use std::{convert::Infallible, time::Duration};
use tokio::time::{Instant, sleep};

/// After this time without a failure, the next one counts as a new problem.
const STABLE_TIME: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, Debug)]
pub struct RecoverySchedule {
    /// Doubles with every attempt.
    pub first_delay: Duration,
    pub max_delay: Duration,
    /// Number of attempts before [`maintain`] gives up; 0 means that it never does.
    pub max_attempts: u32,
}

impl RecoverySchedule {
    pub fn new(max_attempts: u32) -> Self {
        Self {
            first_delay: Duration::from_secs(5),
            max_delay: Duration::from_secs(300),
            max_attempts,
        }
    }

    fn delay(&self, failures: u32) -> Duration {
        self.first_delay
            .saturating_mul(2_u32.saturating_pow(failures))
            .min(self.max_delay)
    }
}

/// Checks bash once and makes it unavailable if that fails.
pub async fn check_at_startup(state: &AppState) {
    if let Some(supervisor) = &state.command_supervisor
        && let Err(error) = run(state, supervisor).await
    {
        state.bash_health.latch_self_check_failure(error);
    }
}

/// Retries failed cleanups, and makes bash available again after a failure. Returns the last
/// problem when it gives up, which only happens if bash has worked before: restarting a runtime
/// with a wrong configuration does not help, and its file endpoints work.
pub async fn maintain(state: AppState, schedule: RecoverySchedule) -> String {
    let Some(supervisor) = &state.command_supervisor else {
        return std::future::pending().await;
    };
    tokio::select! {
        error = recover_bash(&state, supervisor, schedule) => error,
        never = retry_cleanup(supervisor, schedule) => match never {},
    }
}

async fn retry_cleanup(supervisor: &CommandSupervisor, schedule: RecoverySchedule) -> Infallible {
    let mut failures = 0;
    loop {
        supervisor.wait_for_leftovers().await;
        sleep(schedule.delay(failures)).await;
        match supervisor.clean_up_leftovers().await {
            Ok(()) => failures = 0,
            Err(error) => {
                failures = failures.saturating_add(1);
                tracing::warn!(%error, failures, "command cleanup failed again");
            }
        }
    }
}

async fn recover_bash(
    state: &AppState,
    supervisor: &CommandSupervisor,
    schedule: RecoverySchedule,
) -> String {
    let health = &state.bash_health;
    let mut has_worked = !matches!(health.failure(), Some(("self_check", _)));
    let mut attempts = 0;
    let mut recovered_at = None::<Instant>;
    loop {
        health.wait_until_unavailable().await;
        // Otherwise the self-check passes although other commands fail. Attempts are counted on,
        // so that this ends, too.
        if recovered_at.is_some_and(|at| at.elapsed() >= STABLE_TIME) {
            attempts = 0;
        }
        recovered_at = None;
        if has_worked && schedule.max_attempts > 0 && attempts >= schedule.max_attempts {
            return health.reason();
        }
        sleep(schedule.delay(attempts)).await;
        attempts = attempts.saturating_add(1);
        match try_recovery(state, supervisor).await {
            Ok(()) => {
                health.recover();
                has_worked = true;
                recovered_at = Some(Instant::now());
                tracing::info!(attempts, "bash is available again");
            }
            Err(error) => tracing::warn!(%error, attempts, "bash is still unavailable"),
        }
    }
}

async fn try_recovery(state: &AppState, supervisor: &CommandSupervisor) -> Result<(), String> {
    state.bash_health.wait_for_drain().await;
    let cleaned = supervisor.clean_up_leftovers().await;
    if supervisor.leftovers_may_run() {
        return Err(cleaned
            .err()
            .unwrap_or_else(|| "processes of a command may still run".to_string()));
    }
    run(state, supervisor).await
}

async fn run(state: &AppState, supervisor: &CommandSupervisor) -> Result<(), String> {
    let root = namespace::create_private_dir(&state.workspace_root, ".check-")
        .map_err(|error| format!("{error:#}"))?;
    let mut directory = supervisor.own_directory(root.clone());
    let result = run_command(state, supervisor, root).await;
    if let Err(error) = directory.remove().await {
        tracing::warn!(%error, "cleanup after the self-check failed and will be tried again");
    }
    result
}

async fn run_command(
    state: &AppState,
    supervisor: &CommandSupervisor,
    workspace_root: std::path::PathBuf,
) -> Result<(), String> {
    let supervisor = supervisor.for_self_check();
    let state = AppState {
        workspace_root,
        bash_health: supervisor.health(),
        command_supervisor: Some(supervisor),
        namespace_gate: NamespaceGate::default(),
        metrics: Default::default(),
        ..state.clone()
    };
    let request = BashRequest {
        common: CommonRequest {
            namespace: "self-check".to_string(),
            run_id: "self-check".to_string(),
            cwd: crate::default_cwd(),
        },
        command: "true".to_string(),
        timeout: "10s".to_string(),
        timeout_ms: None,
        bash_env_version: None,
        env: Default::default(),
        skill_env: Vec::new(),
    };
    let failed = |error: crate::RuntimeError| match error.source {
        Some(source) => format!("{}: {source}", error.message),
        None => error.message,
    };
    let identity = RuntimeIdentity::from_common(&request.common).map_err(failed)?;
    let lease = state
        .namespace_gate
        .acquire_use(identity.namespace_key())
        .await;
    let output = run_bash(&state, &request, &identity, lease)
        .await
        .map_err(failed)?;
    if output.exit_code != 0 {
        return Err(format!(
            "command ended with {} {}: {}",
            output.termination,
            output.exit_code,
            output.stderr.trim()
        ));
    }
    Ok(())
}
