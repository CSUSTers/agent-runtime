use super::{BashHealth, CommandCgroup, supervision};
use crate::runtime_fetch_proxy::CommandLifecycleLease;
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{process::Child, sync::Notify};

const CHILD_EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Everything that has to be cleaned up after a command. What is left when it is dropped, for
/// example because the cleanup failed, goes to the list of leftovers and is tried again later.
pub(crate) struct CommandResources {
    pub(super) child: Option<Child>,
    pub(super) cgroup: Option<CommandCgroup>,
    pub(super) directory: Option<PathBuf>,
    pub(super) lifecycle: Option<CommandLifecycleLease>,
    /// All processes of the command have ended.
    killed: bool,
    leftovers: Leftovers,
}

impl CommandResources {
    pub(super) fn new(leftovers: Leftovers, directory: Option<PathBuf>) -> Self {
        Self {
            child: None,
            cgroup: None,
            directory,
            lifecycle: None,
            killed: false,
            leftovers,
        }
    }

    /// Ends the command and removes everything. An error means that a process of the command may
    /// still run; bash is unavailable then. Other failures are only logged and tried again later.
    pub(super) async fn finish(&mut self, health: &BashHealth) -> Result<(), String> {
        if let Some(lifecycle) = &self.lifecycle {
            lifecycle.request_revoke();
        }
        let killed = self.kill().await;
        if let Err(error) = &killed {
            health.latch_cleanup_failure(error);
        }
        self.drain_fetch_sessions().await;
        killed?;

        let name = self.cgroup.as_ref().map(|cgroup| cgroup.name().to_string());
        if let Err(error) = self.remove().await {
            tracing::warn!(%error, "command cleanup is incomplete and will be tried again");
        }
        if let Some(name) = name
            && self.cgroup.is_none()
        {
            tracing::info!(command_cgroup = %name, "command_cgroup_cleanup_complete");
        }
        Ok(())
    }

    async fn kill(&mut self) -> Result<(), String> {
        if let Some(child) = &mut self.child {
            // The child comes before the cgroup: a launcher that has not joined the cgroup yet
            // would survive cgroup.kill and start the command afterwards.
            supervision::kill_process_group(child.id());
            let _ = child.start_kill();
            if tokio::time::timeout(CHILD_EXIT_TIMEOUT, child.wait())
                .await
                .is_ok()
            {
                self.child = None;
            }
        }
        if let Some(cgroup) = &self.cgroup {
            cgroup
                .kill_and_wait()
                .await
                .map_err(|error| error.to_string())?;
        }
        if self.child.is_some() {
            return Err("the command did not exit after SIGKILL".to_string());
        }
        self.killed = true;
        Ok(())
    }

    async fn drain_fetch_sessions(&mut self) {
        let Some(lifecycle) = self.lifecycle.take() else {
            return;
        };
        let cgroup = self.cgroup.as_ref().map_or("", |cgroup| cgroup.name());
        match lifecycle.revoke_and_wait().await {
            Ok(receipt) => tracing::info!(
                command_cgroup = %cgroup,
                control_reader_outcome = receipt.control_reader.marker_label(),
                spawned_sessions = receipt.guardian.spawned_sessions,
                joined_sessions = receipt.guardian.joined_sessions,
                joinset_empty = receipt.guardian.joinset_empty,
                job_channel_closed = receipt.guardian.job_channel_closed,
                "command_binding_owned_drain_complete"
            ),
            Err(error) => tracing::warn!(
                command_cgroup = %cgroup,
                %error,
                "fetch sessions of the command did not end properly"
            ),
        }
    }

    pub(crate) async fn remove(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Some(cgroup) = &self.cgroup {
            match cgroup.remove().await {
                Ok(()) => self.cgroup = None,
                Err(error) => errors.push(error.to_string()),
            }
        }
        if let Some(directory) = &self.directory {
            match supervision::cleanup_directory(Some(directory)).await {
                Ok(()) => self.directory = None,
                Err(error) => errors.push(format!("remove {}: {error}", directory.display())),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

impl Drop for CommandResources {
    fn drop(&mut self) {
        if let Some(lifecycle) = &self.lifecycle {
            lifecycle.request_revoke();
        }
        if self.child.is_some() || self.cgroup.is_some() || self.directory.is_some() {
            self.leftovers.push(Leftover {
                child: self.child.take(),
                cgroup: self.cgroup.take(),
                directory: self.directory.take(),
                killed: self.killed,
            });
        }
    }
}

struct Leftover {
    child: Option<Child>,
    cgroup: Option<CommandCgroup>,
    directory: Option<PathBuf>,
    killed: bool,
}

/// What could not be cleaned up yet.
#[derive(Clone, Default)]
pub(super) struct Leftovers(Arc<LeftoversInner>);

#[derive(Default)]
struct LeftoversInner {
    list: Mutex<VecDeque<Leftover>>,
    added: Notify,
    /// Held while entries are taken out of the list to clean them up.
    cleaning: tokio::sync::Mutex<()>,
}

impl Leftovers {
    fn lock(&self) -> MutexGuard<'_, VecDeque<Leftover>> {
        self.0.list.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, leftover: Leftover) {
        self.lock().push_back(leftover);
        self.0.added.notify_waiters();
    }

    pub(super) fn len(&self) -> usize {
        self.lock().len()
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn wait_until_added(&self) {
        loop {
            let added = self.0.added.notified();
            if self.len() > 0 {
                return;
            }
            added.await;
        }
    }

    /// Whether a process of a command may still run.
    #[cfg(target_os = "linux")]
    pub(super) fn may_run(&self) -> bool {
        self.lock().iter().any(|leftover| {
            !leftover.killed && (leftover.child.is_some() || leftover.cgroup.is_some())
        })
    }

    /// Tries everything once and reports the first failure.
    pub(super) async fn clean_up(&self) -> Result<(), String> {
        let _cleaning = self.0.cleaning.lock().await;
        let mut result = Ok(());
        for _ in 0..self.len() {
            let Some(leftover) = self.lock().pop_front() else {
                break;
            };
            // Whatever remains goes back to the list when `resources` is dropped.
            let mut resources = CommandResources {
                child: leftover.child,
                cgroup: leftover.cgroup,
                directory: leftover.directory,
                lifecycle: None,
                killed: leftover.killed,
                leftovers: self.clone(),
            };
            let cleaned = match resources.kill().await {
                Ok(()) => resources.remove().await,
                Err(error) => Err(error),
            };
            result = result.and(cleaned);
        }
        result
    }
}
