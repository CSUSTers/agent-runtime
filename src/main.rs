#[cfg(target_os = "linux")]
use agent_runtime::cgroup::CgroupConfig;
use agent_runtime::{
    AppState, ResolvedSandbox, RuntimeAuth, app,
    background::BackgroundExecs,
    cgroup::CgroupMode,
    config::{RuntimeConfig, RuntimeFetchConfig},
    exec::{BashHealth, CommandSupervisor},
    namespace_gate::NamespaceGate,
    resolve_sandbox,
    runtime_fetch_proxy::RuntimeFetchProxy,
    runtime_security::RuntimeFetchSecurity,
    serve::{ConnectionLimits, serve},
    skills::FrozenSkillSnapshot,
    trace::JsonlTraceSink,
    workspace_budget::WorkspaceBudget,
};
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::{env, path::Path};
use tokio::net::TcpListener;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing_subscriber::{EnvFilter, fmt};
use zeroize::Zeroize;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => {}
        [command] if command == "healthcheck" => {
            let addr = agent_runtime::config::listen_addr(|name| env::var(name).ok())?;
            return Ok(agent_runtime::healthcheck::check(addr)?);
        }
        _ => anyhow::bail!("usage: agent-runtime [healthcheck]"),
    }
    ensure_production_platform()?;
    agent_runtime::sandbox::harden_runtime_supervisor()?;
    init_tracing();

    let mut config = RuntimeConfig::from_env(|name| env::var(name).ok())?;
    #[cfg(unix)]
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
            limits,
            require_for_readiness,
            ..
        } => {
            let mut signing_key = config
                .fetch
                .load_signing_key()?
                .expect("enabled fetch configuration has a signing key");
            let security = RuntimeFetchSecurity::new(socket_path, &signing_key, limits.clone())?;
            signing_key.zeroize();
            (
                RuntimeFetchProxy::enabled(security, workspace_budget.clone()),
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

    let workspace_root_lock = agent_runtime::workspace_sweep::sweep(&workspace_budget).await;
    let shutdown = CancellationToken::new();
    let background_tasks = TaskTracker::new();
    let execs = BackgroundExecs::new(config.exec_limits);
    let state = AppState {
        workspace_root: workspace_budget.root().to_path_buf(),
        skills_root: config.skills_root.clone(),
        skill_snapshot,
        auth: RuntimeAuth::Token(config.auth_token),
        admin_token: config.admin_token,
        max_output_chars: config.max_output_chars,
        max_json_body_bytes: config.max_json_body_bytes,
        command_timeout: config.command_timeout,
        trace_sink: match config.trace_jsonl_path {
            Some(path) => JsonlTraceSink::new(path, config.trace_max_bytes, config.trace_max_files),
            None => JsonlTraceSink::disabled(),
        },
        bash_sandbox,
        command_supervisor: command_supervisor.clone(),
        bash_health,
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

    #[cfg(target_os = "linux")]
    agent_runtime::self_check::check_at_startup(&state).await;
    #[cfg(target_os = "linux")]
    let bash_given_up = agent_runtime::self_check::maintain(
        state.clone(),
        agent_runtime::self_check::RecoverySchedule::new(config.bash_recovery_attempts),
    );
    #[cfg(not(target_os = "linux"))]
    let bash_given_up = std::future::pending::<String>();

    // Another runtime with the same root would not notice that a workspace is deleted.
    if let Some(ttl) = config.workspace_ttl
        && workspace_root_lock.is_some()
    {
        background_tasks.spawn(agent_runtime::expire_workspaces(state.clone(), ttl));
    }

    // Before anybody can see that the runtime is ready, and send a signal.
    let shutdown_signal = shutdown_signal()?;
    let listener = TcpListener::bind(config.listen_addr).await?;
    tracing::info!(addr = %listener.local_addr()?, "agent runtime listening");
    let shutdown_supervisor = command_supervisor.clone();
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
        if let Some(supervisor) = shutdown_supervisor {
            supervisor.shutdown().await;
        }
    })
    .await;
    background_tasks.close();
    background_tasks.wait().await;
    if let Some(supervisor) = &command_supervisor {
        supervisor.shutdown().await;
    }
    execs.wait_until_ended().await;
    let proxy_shutdown = fetch_proxy.shutdown().await;
    let stale_recovery = match &command_supervisor {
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
#[cfg(target_os = "linux")]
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

#[cfg(not(target_os = "linux"))]
fn shutdown_signal() -> std::io::Result<impl Future<Output = ()>> {
    Ok(async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

fn ensure_production_platform() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        anyhow::bail!("agent runtime production execution requires Linux")
    }
}

#[cfg(target_os = "linux")]
fn exec_helper_path(config: &RuntimeConfig) -> PathBuf {
    config.exec_helper.clone().unwrap_or_else(|| {
        env::current_exe()
            .unwrap_or_else(|_| PathBuf::from("agent-runtime"))
            .with_file_name("agent-runtime-exec")
    })
}

async fn set_up_bash(
    config: &RuntimeConfig,
    workspace_root: &Path,
) -> (ResolvedSandbox, Result<CommandSupervisor, BashHealth>) {
    let unavailable = ResolvedSandbox {
        configured: config.bash_sandbox,
        landlock_policy: config.bash_landlock,
        ..Default::default()
    };
    let Some(cgroup) = &config.cgroup else {
        return (unavailable, Err(BashHealth::disabled()));
    };
    #[cfg(target_os = "linux")]
    let probe = agent_runtime::sandbox::namespace::probe_sandbox(
        workspace_root,
        &exec_helper_path(config),
        config.bash_landlock,
    )
    .await;
    #[cfg(not(target_os = "linux"))]
    let probe = {
        let _ = workspace_root;
        agent_runtime::SandboxProbeResult::default()
    };
    match resolve_sandbox(config.bash_sandbox, config.bash_landlock, probe) {
        Ok(mut sandbox) => {
            sandbox.readonly_paths = config.sandbox_readonly_paths.clone();
            if let Some(reason) = &sandbox.fallback_reason {
                tracing::warn!(%reason, "falling back to proot");
            }
            if let Some(error) = &sandbox.loopback_error {
                tracing::warn!(%error, "commands cannot use the loopback network");
            }
            (sandbox, production_command_supervisor(config, cgroup).await)
        }
        Err(error) => {
            tracing::error!(%error, "bash disabled: sandbox unavailable");
            let health = BashHealth::unavailable("bash unavailable: sandbox is unavailable", error);
            (unavailable, Err(health))
        }
    }
}

async fn production_command_supervisor(
    config: &RuntimeConfig,
    cgroup: &CgroupMode,
) -> Result<CommandSupervisor, BashHealth> {
    #[cfg(target_os = "linux")]
    {
        let limits = &config.command_limits;
        let (commands_root, parent) = cgroup
            .prepare(
                limits,
                config.allow_unlimited_parent,
                config.exec_limits.ended_output_bytes(),
            )
            .map_err(|error| {
                tracing::error!(%error, "bash disabled: runtime cgroup topology validation failed");
                BashHealth::unavailable(
                    "bash unavailable: runtime cgroup topology is invalid",
                    error.to_string(),
                )
            })?;
        let max_concurrent = config
            .max_concurrent_commands
            .unwrap_or_else(|| parent.max_concurrent_commands(limits));
        match CommandSupervisor::production_with_rlimits(
            CgroupConfig {
                root: commands_root,
                limits: limits.clone(),
            },
            config.rlimits(&parent),
            exec_helper_path(config),
        ) {
            Ok(supervisor) => match supervisor.recover_stale().await {
                Ok(()) => Ok(supervisor
                    .with_max_concurrent(max_concurrent as usize, config.command_queue_timeout)),
                Err(error) => {
                    tracing::error!(%error, "bash disabled: stale cgroup recovery failed");
                    Err(BashHealth::unavailable(
                        "bash unavailable: stale cgroup recovery failed",
                        error.to_string(),
                    ))
                }
            },
            Err(error) => {
                tracing::error!(%error, "bash disabled: cgroup v2 delegation is not ready");
                Err(BashHealth::unavailable(
                    "bash unavailable: cgroup v2 delegation is not ready",
                    error.to_string(),
                ))
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config, cgroup);
        Err(BashHealth::unavailable(
            "bash unavailable: agent runtime production execution requires Linux",
            "",
        ))
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    fmt().with_env_filter(filter).json().init();
}

#[cfg(test)]
mod tests {
    #[cfg(not(target_os = "linux"))]
    use super::ensure_production_platform;
    use super::shutdown_result;

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn non_linux_production_start_is_rejected() {
        assert_eq!(
            ensure_production_platform().unwrap_err().to_string(),
            "agent runtime production execution requires Linux"
        );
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
