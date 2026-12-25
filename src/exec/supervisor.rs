use super::*;

#[cfg(test)]
pub(super) mod test_support;

#[derive(Clone)]
pub struct CommandSupervisor {
    pub(super) inner: Arc<SupervisorInner>,
    slots: Slots,
}

pub(super) struct SupervisorInner {
    pub(super) backend: Arc<SupervisorBackend>,
    pub(super) health: BashHealth,
    pub(super) leftovers: Leftovers,
}

pub(super) enum SupervisorBackend {
    #[cfg(target_os = "linux")]
    Production(ProductionBackend),
    #[cfg(any(test, not(target_os = "linux")))]
    Direct(DirectBackend),
}

#[cfg(target_os = "linux")]
pub(super) struct ProductionBackend {
    pub(super) cgroups: CgroupManager,
    pub(super) exec_helper: PathBuf,
    pub(super) rlimits: RlimitSpec,
}

/// Runs the target without the exec helper and its sandbox. Only tests can create it; elsewhere than
/// on Linux it takes the place of the production backend, so that everything around it compiles.
#[cfg(any(test, not(target_os = "linux")))]
pub(super) struct DirectBackend {
    pub(super) cgroups: Option<CgroupManager>,
    pub(super) cpu_budget: Duration,
    pub(super) exec_status: DirectExecStatus,
}

/// What the supervisor reads from the startup status pipe.
#[cfg(any(test, not(target_os = "linux")))]
pub(super) enum DirectExecStatus {
    Payload(Vec<u8>),
    /// The launcher is ready after this time. The target replaces it after the deadline.
    Late(Duration),
    Pending,
    ReadError,
}

pub struct CommandHandle {
    pub(super) cancel: watch::Sender<bool>,
    pub(super) started: oneshot::Receiver<()>,
    pub(super) stdin: Option<ChildStdin>,
    pub(super) result: JoinHandle<Result<CommandOutput, SupervisorError>>,
}

impl CommandSupervisor {
    pub fn production(config: CgroupConfig, exec_helper: PathBuf) -> Result<Self, SupervisorError> {
        Self::production_with_rlimits(config, RlimitSpec::approved_defaults(), exec_helper)
    }

    pub fn production_with_rlimits(
        config: CgroupConfig,
        rlimits: RlimitSpec,
        exec_helper: PathBuf,
    ) -> Result<Self, SupervisorError> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (config, rlimits, exec_helper);
            Err(SupervisorError::Unavailable(
                "agent runtime production execution requires Linux".to_string(),
            ))
        }
        #[cfg(target_os = "linux")]
        {
            sandbox::check_close_range().map_err(|error| {
                SupervisorError::Unavailable(format!(
                    "the close_range system call does not work: {error}"
                ))
            })?;
            let metadata = std::fs::metadata(&exec_helper).map_err(|error| {
                SupervisorError::Unavailable(format!(
                    "exec helper {} is unavailable: {error}",
                    exec_helper.display()
                ))
            })?;
            if !metadata.is_file() {
                return Err(SupervisorError::Unavailable(format!(
                    "exec helper {} is not a file",
                    exec_helper.display()
                )));
            }
            let cgroups = CgroupManager::validate(config.root, config.limits)?;
            Ok(Self::new(SupervisorInner {
                backend: Arc::new(SupervisorBackend::Production(ProductionBackend {
                    cgroups,
                    exec_helper,
                    rlimits,
                })),
                health: BashHealth::ready(),
                leftovers: Leftovers::default(),
            }))
        }
    }

    fn new(inner: SupervisorInner) -> Self {
        Self {
            inner: Arc::new(inner),
            slots: Slots::unlimited(),
        }
    }

    /// Lets at most `max` holders of [`Self::command_slot`] run at the same time.
    pub fn with_max_concurrent(mut self, max: usize, queue_timeout: Duration) -> Self {
        self.slots.max = max;
        self.slots.queue_timeout = queue_timeout;
        self
    }

    /// Lets at most `max` of them belong to the same namespace.
    pub fn with_max_per_namespace(mut self, max: usize) -> Self {
        self.slots.max_per_namespace = max;
        self
    }

    pub(crate) fn max_concurrent(&self) -> usize {
        self.slots.max
    }

    /// Waits until another command may run. The caller keeps the slot until everything that the
    /// command used has been cleaned up. For `background`, see [`CommandOptions::background`].
    pub async fn command_slot(
        &self,
        namespace_key: &str,
        background: bool,
    ) -> Result<CommandSlot, SupervisorError> {
        self.slots.acquire(namespace_key, background).await
    }

    pub fn health(&self) -> BashHealth {
        self.inner.health.clone()
    }

    pub(crate) fn with_health(mut self, health: BashHealth) -> Self {
        self.inner = Arc::new(SupervisorInner {
            backend: Arc::clone(&self.inner.backend),
            health,
            leftovers: self.inner.leftovers.clone(),
        });
        self
    }

    /// Rejects new commands, cancels the running ones and waits until they are cleaned up.
    pub async fn shutdown(&self) {
        self.inner.health.begin_shutdown();
        self.inner.health.wait_for_drain().await;
    }

    /// Runs commands in the same way, but their failures do not affect the health of this one.
    pub(crate) fn for_self_check(&self) -> Self {
        Self::new(SupervisorInner {
            backend: Arc::clone(&self.inner.backend),
            health: BashHealth::unlogged(),
            leftovers: self.inner.leftovers.clone(),
        })
    }

    /// Makes sure that the directory is removed at some time, also if the caller is canceled.
    pub(crate) fn own_directory(&self, directory: PathBuf) -> CommandResources {
        CommandResources::new(self.inner.leftovers.clone(), Some(directory))
    }

    pub(crate) async fn wait_for_leftovers(&self) {
        self.inner.leftovers.wait_until_added().await;
    }

    pub(crate) async fn clean_up_leftovers(&self) -> Result<(), String> {
        self.inner.leftovers.clean_up().await
    }

    /// Whether processes of an earlier command may still run.
    pub(crate) fn leftovers_may_run(&self) -> bool {
        self.inner.leftovers.may_run()
    }

    /// Removes what is left of commands that nobody runs any more: cgroups of an earlier runtime
    /// and what could not be removed when a command ended.
    pub async fn recover_stale(&self) -> Result<(), SupervisorError> {
        let cgroups = match &*self.inner.backend {
            #[cfg(target_os = "linux")]
            SupervisorBackend::Production(backend) => backend
                .cgroups
                .recover_stale()
                .await
                .map_err(|error| SupervisorError::Cleanup(error.to_string())),
            #[cfg(any(test, not(target_os = "linux")))]
            SupervisorBackend::Direct(_) => Ok(()),
        };
        let leftovers = self.inner.leftovers.clean_up().await;
        cgroups.and(leftovers.map_err(SupervisorError::Cleanup))
    }
}
