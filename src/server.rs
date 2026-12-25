use agent_runtime::{
    AppState, ResolvedSandbox, RuntimeAuth, app,
    background::BackgroundExecs,
    cgroup::{CgroupConfig, CgroupMode},
    config::{Environment, RuntimeConfig, RuntimeFetchConfig, load_signing_key},
    exec::{BashHealth, CommandSupervisor},
    namespace_gate::NamespaceGate,
    resolve_sandbox,
    runtime_fetch_proxy::RuntimeFetchProxy,
    runtime_security::RuntimeFetchSecurity,
    self_check::{RecoverySchedule, check_at_startup, maintain, set_up_later},
    serve::{ConnectionLimits, serve},
    skills::FrozenSkillSnapshot,
    trace::JsonlTraceSink,
    workspace_budget::WorkspaceBudget,
    workspace_sweep::{sweep, wait_for_lock},
};
use std::{
    env,
    path::{Path, PathBuf},
};
use tokio::net::TcpListener;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing_subscriber::{EnvFilter, fmt};
use zeroize::Zeroize;

#[tokio::main]
pub async fn run() -> anyhow::Result<()> {
    agent_runtime::sandbox::harden_runtime_supervisor()?;
    init_tracing();

    let environment = Environment::default();
    let mut config = RuntimeConfig::from_env(|name| environment.get(name))?;
    let unused = environment.unused();
    if !unused.is_empty() {
        tracing::warn!(
            names = unused.join(", "),
            "environment variables have no effect"
        );
    }
    anyhow::ensure!(
        config.allow_root || !rustix::process::geteuid().is_root(),
        "the runtime must not run as root, because commands would keep the rights of root in their sandbox; for root without rights on the host, as in a rootless container, set AGENT_RUNTIME_ALLOW_ROOT=true"
    );
    config.resolve_roots()?;
    let config = config;
    let skill_snapshot = FrozenSkillSnapshot::load(config.skills_root.as_deref())?;
    let workspace_budget = WorkspaceBudget::with_namespace_limit(
        &config.workspace_root,
        config.workspace_max_bytes,
        config.namespace_max_bytes,
    )?;
    let (fetch_proxy, require_fetch_for_readiness) = match &config.fetch {
        RuntimeFetchConfig::Disabled => {
            (RuntimeFetchProxy::disabled(workspace_budget.clone()), false)
        }
        RuntimeFetchConfig::Enabled {
            socket_path,
            hmac_key_file,
            limits,
            default_policy,
            require_for_readiness,
        } => {
            let mut signing_key = load_signing_key("AGENT_FETCH_HMAC_KEY_FILE", hmac_key_file)?;
            let security = RuntimeFetchSecurity::new(socket_path, &signing_key, limits.clone())?;
            signing_key.zeroize();
            (
                RuntimeFetchProxy::enabled(security, workspace_budget.clone())
                    .with_policy(default_policy),
                *require_for_readiness,
            )
        }
    };
    let (bash_sandbox, command_supervisor) = set_up_bash(&config, workspace_budget.root()).await;
    let (command_supervisor, bash_health) = match command_supervisor {
        Ok(supervisor) => {
            let health = supervisor.health();
            (Some(supervisor), health)
        }
        Err(health) => (None, health),
    };

    let root_lock = sweep(&workspace_budget).await;
    let shutdown = CancellationToken::new();
    let background_tasks = TaskTracker::new();
    let execs = BackgroundExecs::new(config.exec_limits);
    let state = AppState {
        workspace_root: workspace_budget.root().to_path_buf(),
        skills_root: config.skills_root.clone(),
        skill_snapshot,
        auth: RuntimeAuth::Token(config.auth_token.clone()),
        admin_token: config.admin_token.clone(),
        max_output_chars: config.max_output_chars,
        max_json_body_bytes: config.max_json_body_bytes,
        command_timeout: config.command_timeout,
        trace_sink: match config.trace_jsonl_path.clone() {
            Some(path) => JsonlTraceSink::new(path, config.trace_max_bytes, config.trace_max_files),
            None => JsonlTraceSink::disabled(),
        },
        bash_sandbox,
        command_supervisor,
        late_bash: Default::default(),
        bash_health,
        capabilities: config.capabilities(),
        programs: Default::default(),
        fetch_proxy: fetch_proxy.clone(),
        require_fetch_for_readiness,
        workspace_budget,
        namespace_gate: NamespaceGate::default(),
        read_bytes_max_bytes: config.read_bytes_max_bytes,
        transfer_idle_timeout: config.transfer_idle_timeout,
        shutdown: shutdown.clone(),
        trash: Default::default(),
        last_use: Default::default(),
        background_tasks: background_tasks.clone(),
        execs: execs.clone(),
        metrics: Default::default(),
    };

    let bash_state = state.clone();
    check_at_startup(&bash_state).await;
    let bash_given_up = async {
        let schedule = RecoverySchedule::new(config.bash_recovery_attempts);
        let set_up = async || set_up_bash(&config, &bash_state.workspace_root).await;
        set_up_later(&bash_state, schedule, set_up).await;
        maintain(bash_state.clone(), schedule).await
    };

    // Another runtime with the same root would not notice that a workspace is deleted. The lock is
    // the result of the task, so it is held until this function returns.
    let _root_lock = background_tasks.spawn({
        let (state, ttl) = (state.clone(), config.workspace_ttl);
        async move {
            let lock = match root_lock {
                Some(lock) => lock,
                None => {
                    let lock = wait_for_lock(&state.workspace_root);
                    state.shutdown.run_until_cancelled(lock).await?
                }
            };
            if let Some(ttl) = ttl {
                agent_runtime::expire_workspaces(state, ttl).await;
            }
            Some(lock)
        }
    });

    // Before anybody can see that the runtime is ready, and send a signal.
    let shutdown_signal = shutdown_signal()?;
    let listener = TcpListener::bind(config.listen_addr).await?;
    tracing::info!(addr = %listener.local_addr()?, "agent runtime listening");
    let limits = ConnectionLimits {
        max_connections: config.max_connections as usize,
        header_timeout: config.header_timeout,
        write_timeout: config.transfer_idle_timeout,
    };
    let mut bash_result = Ok(());
    serve(listener, app(state), limits, async {
        tokio::select! {
            () = shutdown_signal => {}
            reason = bash_given_up => {
                tracing::error!(%reason, "bash did not become available again, shutting down");
                bash_result = Err(anyhow::anyhow!(reason));
            }
        }
        shutdown.cancel();
        if let Some(supervisor) = bash_state.supervisor() {
            supervisor.shutdown().await;
        }
    })
    .await;
    background_tasks.close();
    background_tasks.wait().await;
    if let Some(supervisor) = bash_state.supervisor() {
        supervisor.shutdown().await;
    }
    execs.wait_until_ended().await;
    let proxy_shutdown = fetch_proxy.shutdown().await;
    let stale_recovery = match bash_state.supervisor() {
        Some(supervisor) => supervisor.recover_stale().await,
        None => Ok(()),
    };
    shutdown_result([
        bash_result,
        proxy_shutdown.map_err(anyhow::Error::from),
        stale_recovery.map_err(anyhow::Error::from),
    ])
}

/// Every step of the shutdown runs, also after a failed one. This reports all failures together.
fn shutdown_result<const N: usize>(steps: [anyhow::Result<()>; N]) -> anyhow::Result<()> {
    let failures = steps
        .into_iter()
        .filter_map(Result::err)
        .map(|error| format!("{error:#}"))
        .collect::<Vec<_>>();
    anyhow::ensure!(
        failures.is_empty(),
        "shutdown failed: {}",
        failures.join("; ")
    );
    Ok(())
}

/// Installs the handlers at once. The returned future waits for a signal.
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

fn exec_helper_path(config: &RuntimeConfig) -> PathBuf {
    config.exec_helper.clone().unwrap_or_else(|| {
        env::current_exe()
            .unwrap_or_else(|_| PathBuf::from("agent-runtime"))
            .with_file_name("agent-runtime-exec")
    })
}

/// `summary` is sent to callers of bash.
fn unavailable(summary: &'static str, error: impl std::fmt::Display) -> BashHealth {
    tracing::error!(%error, "{summary}");
    BashHealth::unavailable(summary, error.to_string())
}

/// Can be repeated after a failure.
async fn set_up_bash(
    config: &RuntimeConfig,
    workspace_root: &Path,
) -> (ResolvedSandbox, Result<CommandSupervisor, BashHealth>) {
    let no_sandbox = ResolvedSandbox {
        configured: config.bash_sandbox,
        landlock_policy: config.bash_landlock,
        ..Default::default()
    };
    let Some(cgroup) = &config.cgroup else {
        return (no_sandbox, Err(BashHealth::disabled()));
    };
    let helper = exec_helper_path(config);
    let probe = agent_runtime::sandbox::namespace::probe_sandbox(workspace_root, &helper).await;
    match resolve_sandbox(config.bash_sandbox, config.bash_landlock, probe) {
        Ok(mut sandbox) => {
            sandbox.readonly_paths = config.sandbox_readonly_paths.clone();
            if let Some(reason) = &sandbox.fallback_reason {
                tracing::warn!(%reason, "falling back to proot");
            }
            if sandbox.effective == agent_runtime::BashSandboxMode::Proot
                && let Some(skills) = &config.skills_root
                && rustix::fs::access(skills, rustix::fs::Access::WRITE_OK).is_ok()
            {
                tracing::warn!(skills = %skills.display(), "with proot, commands run as the user of the runtime, who can write to the skills; give them to another user or mount them read-only");
            }
            if let Some(error) = &sandbox.loopback_error {
                tracing::warn!(%error, "commands cannot use the loopback network");
            }
            (sandbox, production_command_supervisor(config, cgroup).await)
        }
        Err(error) => {
            let health = unavailable("bash unavailable: sandbox is unavailable", error);
            (no_sandbox, Err(health))
        }
    }
}

async fn production_command_supervisor(
    config: &RuntimeConfig,
    cgroup: &CgroupMode,
) -> Result<CommandSupervisor, BashHealth> {
    let limits = &config.command_limits;
    let (commands_root, parent) = cgroup
        .prepare(
            limits,
            config.allow_unlimited_parent,
            config.exec_limits.ended_output_bytes(),
        )
        .map_err(|error| {
            unavailable(
                "bash unavailable: runtime cgroup topology is invalid",
                error,
            )
        })?;
    let max_concurrent = config
        .max_concurrent_commands
        .unwrap_or_else(|| parent.max_concurrent_commands(limits));
    let supervisor = CommandSupervisor::production_with_rlimits(
        CgroupConfig {
            root: commands_root,
            limits: limits.clone(),
        },
        config.rlimits(&parent),
        exec_helper_path(config),
    )
    .map_err(|error| unavailable("bash unavailable: cgroup v2 delegation is not ready", error))?;
    supervisor
        .recover_stale()
        .await
        .map_err(|error| unavailable("bash unavailable: stale cgroup recovery failed", error))?;
    let max_per_namespace = config
        .max_commands_per_namespace
        .map_or(usize::MAX, |max| max as usize);
    Ok(supervisor
        .with_max_concurrent(max_concurrent as usize, config.command_queue_timeout)
        .with_max_per_namespace(max_per_namespace))
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    fmt()
        .with_env_filter(filter)
        .json()
        // Otherwise events panic when neither stdout nor stderr can be written.
        .log_internal_errors(false)
        .init();
    let print = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        tracing::error!(detail = %panic, "internal error");
        print(panic);
    }));
}

#[cfg(test)]
mod tests {
    use super::{init_tracing, shutdown_result};

    #[test]
    fn a_panic_is_an_error_in_the_log() {
        // The log belongs to the whole process, so the test runs itself again in a new one.
        const CHILD: &str = "TEST_PANIC";
        if std::env::var_os(CHILD).is_some() {
            init_tracing();
            std::thread::spawn(|| panic!("for the log"))
                .join()
                .unwrap_err();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "server::tests::a_panic_is_an_error_in_the_log"])
            // With one thread, the name of the test would be in the same line as the record.
            .args(["--nocapture", "--test-threads=2"])
            .env_remove("RUST_LOG")
            .env(CHILD, "")
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let errors = stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|line| line["level"] == "ERROR")
            .collect::<Vec<_>>();
        assert_eq!(errors.len(), 1, "{stdout}");
        let detail = errors[0]["fields"]["detail"].as_str().unwrap();
        assert!(detail.contains("src/server.rs"), "{detail}");
        assert!(detail.contains("for the log"), "{detail}");
        // Whatever RUST_LOG leaves out, the usual text is still there.
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("for the log"), "{stderr}");
    }

    #[test]
    fn shutdown_reports_all_failures() {
        assert!(shutdown_result([Ok(()), Ok(())]).is_ok());
        let error = shutdown_result([
            Err(anyhow::anyhow!("fetch proxy")),
            Ok(()),
            Err(anyhow::anyhow!("stale cgroup")),
        ])
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "shutdown failed: fetch proxy; stale cgroup"
        );
    }
}
