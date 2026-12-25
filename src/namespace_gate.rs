use crate::scan::{CancellableBlocking, spawn_cancellable_blocking};
use std::{
    collections::{HashMap, HashSet},
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak, atomic::AtomicBool},
    time::Duration,
};
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};

/// Marks a namespace as in use. A reset is refused while any clone is alive.
pub type NamespaceLease = Arc<OwnedRwLockReadGuard<()>>;
/// Keeps everybody else away from a namespace while it is reset or deleted.
pub struct ResetLease {
    // Dropped first, so another reset is refused until this one has ended completely.
    _uses: OwnedRwLockWriteGuard<()>,
    _claim: ResetClaim,
}

#[derive(Clone, Default)]
pub struct NamespaceGate {
    locks: Arc<Mutex<HashMap<String, Weak<RwLock<()>>>>>,
    resets: Resets,
}

/// The namespaces for which a reset runs or waits.
#[derive(Clone, Default)]
struct Resets(Arc<Mutex<HashSet<String>>>);

impl Resets {
    fn keys(&self) -> MutexGuard<'_, HashSet<String>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` if there is a reset already. A second one in the queue would delete what requests
    /// between the two have written.
    fn claim(&self, key: &str) -> Option<ResetClaim> {
        let is_first = self.keys().insert(key.to_string());
        is_first.then(|| ResetClaim {
            resets: self.clone(),
            key: key.to_string(),
        })
    }
}

/// Ends with the reset, also if it gives up or is canceled.
struct ResetClaim {
    resets: Resets,
    key: String,
}

impl Drop for ResetClaim {
    fn drop(&mut self) {
        self.resets.keys().remove(&self.key);
    }
}

impl NamespaceGate {
    pub async fn acquire_use(&self, key: &str) -> NamespaceLease {
        Arc::new(self.lock_for(key).read_owned().await)
    }

    pub fn try_acquire_reset(&self, key: &str) -> Option<ResetLease> {
        let claim = self.resets.claim(key)?;
        let uses = self.lock_for(key).try_write_owned().ok()?;
        Some(ResetLease {
            _uses: uses,
            _claim: claim,
        })
    }

    /// Fails only while a reset runs or waits.
    pub fn try_acquire_use(&self, key: &str) -> Option<NamespaceLease> {
        self.lock_for(key).try_read_owned().ok().map(Arc::new)
    }

    /// Whether a request, a command or a reset uses the namespace.
    pub fn is_active(&self, key: &str) -> bool {
        self.locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .is_some_and(|lock| lock.strong_count() != 0)
    }

    /// Whether a reset runs or waits, so that another one is refused.
    pub fn is_resetting(&self, key: &str) -> bool {
        self.resets.keys().contains(key)
    }

    /// Waits for the end of all uses, but not longer than `limit`. New uses wait behind it. Does not
    /// wait for another reset.
    /// `end_uses` is called repeatedly, because a request can get its lease just before that and
    /// start something afterwards.
    pub(crate) async fn acquire_reset(
        &self,
        key: &str,
        limit: Duration,
        end_uses: impl Fn(),
    ) -> Option<ResetLease> {
        let claim = self.resets.claim(key)?;
        let mut lock = pin!(self.lock_for(key).write_owned());
        let mut give_up = pin!(tokio::time::sleep(limit));
        let mut repeat = tokio::time::interval(Duration::from_millis(50));
        loop {
            tokio::select! {
                // The first poll puts the reset into the queue.
                biased;
                uses = &mut lock => return Some(ResetLease { _uses: uses, _claim: claim }),
                () = &mut give_up => return None,
                _ = repeat.tick() => end_uses(),
            }
        }
    }

    fn lock_for(&self, key: &str) -> Arc<RwLock<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        locks.retain(|_, lock| lock.strong_count() != 0);
        let lock = Arc::new(RwLock::new(()));
        locks.insert(key.to_string(), Arc::downgrade(&lock));
        lock
    }
}

/// Runs `operation` on a blocking thread that owns `lease`. Dropping the returned future sets
/// the flag passed to `operation` but cannot stop the thread, so the namespace has to stay in
/// use until the thread is done: otherwise a reset would delete files that are being written.
pub(crate) fn spawn_leased_blocking<T, F>(
    lease: NamespaceLease,
    operation: F,
) -> CancellableBlocking<T>
where
    T: Send + 'static,
    F: FnOnce(Arc<AtomicBool>) -> T + Send + 'static,
{
    spawn_cancellable_blocking(move |cancel| {
        let _lease = lease;
        operation(cancel)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reset_try_lock_is_namespace_scoped_and_nonblocking() {
        let gate = NamespaceGate::default();
        let active = gate.acquire_use("active").await;

        assert!(gate.try_acquire_reset("active").is_none());
        assert!(!gate.is_resetting("active"));
        let reset = gate.try_acquire_reset("other").unwrap();
        assert!(gate.is_resetting("other"));
        drop(reset);
        assert!(!gate.is_resetting("other"));

        drop(active);
        assert!(gate.try_acquire_reset("active").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiting_reset_refuses_others_until_it_ends() {
        let gate = NamespaceGate::default();
        let active = gate.acquire_use("active").await;
        let limit = Duration::from_secs(30);
        let wait = || gate.acquire_reset("active", limit, || {});

        // One gives up, one is canceled.
        let (first, second) = tokio::join!(biased; wait(), wait());
        assert!(first.is_none() && second.is_none());
        assert!(!gate.is_resetting("active"));
        let canceled = tokio::time::timeout(Duration::from_secs(1), wait());
        assert!(canceled.await.is_err());
        assert!(!gate.is_resetting("active"));

        let second = async {
            assert!(gate.is_resetting("active"));
            assert!(gate.try_acquire_reset("active").is_none());
            assert!(wait().await.is_none());
            drop(active);
        };
        let (first, ()) = tokio::join!(biased; wait(), second);
        assert!(gate.is_resetting("active"));
        assert!(wait().await.is_none());
        drop(first.unwrap());
        assert!(wait().await.is_some());
    }

    #[tokio::test]
    async fn canceled_blocking_operation_keeps_the_namespace_until_it_returns() {
        let gate = NamespaceGate::default();
        let lease = gate.acquire_use("active").await;
        let (canceled, canceled_seen) = tokio::sync::oneshot::channel();
        let (finish, may_finish) = std::sync::mpsc::channel::<()>();
        let task = spawn_leased_blocking(lease, move |cancel| {
            while !cancel.load(std::sync::atomic::Ordering::Acquire) {
                std::thread::yield_now();
            }
            canceled.send(()).unwrap();
            may_finish.recv().unwrap();
        });

        drop(task);
        canceled_seen.await.unwrap();
        assert!(gate.try_acquire_reset("active").is_none());

        finish.send(()).unwrap();
        while gate.try_acquire_reset("active").is_none() {
            tokio::task::yield_now().await;
        }
    }
}
