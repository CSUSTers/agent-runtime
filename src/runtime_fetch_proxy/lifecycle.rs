use std::{
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::time::timeout;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// The tasks that serve the fetch requests of a command, or of all commands of a proxy.
#[derive(Clone, Default)]
pub struct CommandLifecycleLease {
    cancel: CancellationToken,
    tasks: TaskTracker,
    /// The tasks of all commands.
    #[cfg(target_os = "linux")]
    proxy_tasks: TaskTracker,
    /// Held while a finished download is moved to its destination.
    commit: Arc<Mutex<()>>,
}

impl CommandLifecycleLease {
    #[cfg(target_os = "linux")]
    pub(super) fn for_command(&self) -> Self {
        Self {
            cancel: self.cancel.child_token(),
            proxy_tasks: self.tasks.clone(),
            ..Self::default()
        }
    }

    /// Runs the task until it ends or is revoked.
    #[cfg(target_os = "linux")]
    pub(super) fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let cancel = self.cancel.clone();
        let task = async move {
            tokio::select! {
                // First, so that a task that starts too late does nothing.
                biased;
                () = cancel.cancelled() => {}
                () = task => {}
            }
        };
        self.tasks.spawn(self.proxy_tasks.track_future(task));
    }

    #[cfg(target_os = "linux")]
    pub(super) fn running_tasks(&self) -> usize {
        self.tasks.len()
    }

    /// Runs the action unless the tasks are revoked. They cannot be revoked in the meantime.
    pub(super) fn commit<T>(&self, action: impl FnOnce() -> T) -> Option<T> {
        let _commit = self.lock_commit();
        (!self.cancel.is_cancelled()).then(action)
    }

    /// Stops the tasks. No download appears in the workspace after that.
    pub fn request_revoke(&self) {
        let _commit = self.lock_commit();
        self.cancel.cancel();
    }

    /// Can be called again after an error, and at several places at the same time.
    pub async fn revoke_and_wait(&self) -> Result<(), DrainTimeout> {
        self.request_revoke();
        self.tasks.close();
        timeout(DRAIN_TIMEOUT, self.tasks.wait())
            .await
            .map_err(|_| DrainTimeout)
    }

    fn lock_commit(&self) -> MutexGuard<'_, ()> {
        self.commit.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Looks like a task that does not end.
    #[cfg(test)]
    pub(crate) fn stuck_task(&self) -> impl Drop + use<> {
        self.tasks.token()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrainTimeout;

impl fmt::Display for DrainTimeout {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("fetch sessions did not end in time")
    }
}

impl std::error::Error for DrainTimeout {}

#[cfg(all(test, target_os = "linux"))]
mod tests;
