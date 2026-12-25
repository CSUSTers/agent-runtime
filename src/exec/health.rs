#[cfg(any(test, target_os = "linux"))]
use super::SupervisorError;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};
use tokio::sync::{Notify, watch};

const DISABLED_SUMMARY: &str = "bash is disabled in the configuration of the runtime";
const SHUTDOWN_SUMMARY: &str = "bash unavailable: runtime is shutting down";
#[cfg(any(test, target_os = "linux"))]
const CLEANUP_SUMMARY: &str = "bash unavailable: command cleanup failed";
#[cfg(any(test, target_os = "linux"))]
const SELF_CHECK_SUMMARY: &str = "bash unavailable: self-check failed";
#[cfg(any(test, target_os = "linux"))]
const ENFORCEMENT_SUMMARY: &str = "bash unavailable: command enforcement failed";

#[derive(Clone)]
pub struct BashHealth {
    inner: Arc<HealthInner>,
}

struct HealthInner {
    state: Mutex<HealthState>,
    drained: Notify,
    became_unavailable: Notify,
    /// Whether the first failure is logged.
    #[cfg_attr(all(not(test), not(target_os = "linux")), allow(dead_code))]
    log: bool,
}

impl HealthInner {
    fn state(&self) -> MutexGuard<'_, HealthState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Clone)]
struct Unavailable {
    category: &'static str,
    summary: &'static str,
    detail: String,
    since: SystemTime,
}

struct HealthState {
    unavailable: Option<Unavailable>,
    shutting_down: bool,
    #[cfg(any(test, target_os = "linux"))]
    next_command_id: u64,
    active: HashMap<u64, watch::Sender<bool>>,
}

#[cfg(any(test, target_os = "linux"))]
pub(crate) struct ActiveCommandLease {
    command_id: u64,
    inner: Arc<HealthInner>,
}

impl Unavailable {
    fn new(category: &'static str, summary: &'static str, detail: impl Into<String>) -> Self {
        Self {
            category,
            summary,
            detail: detail.into(),
            since: SystemTime::now(),
        }
    }

    fn reason(&self) -> String {
        if self.detail.is_empty() {
            self.summary.to_string()
        } else {
            format!("{}: {}", self.summary, self.detail)
        }
    }
}

impl BashHealth {
    pub fn ready() -> Self {
        Self::with_state(None, true)
    }

    /// For a self-check, whose caller reports the failure.
    #[cfg(target_os = "linux")]
    pub(super) fn unlogged() -> Self {
        Self::with_state(None, false)
    }

    /// `summary` is sent to callers of bash. `detail` may name host paths, so it is only reported
    /// to the operator.
    pub fn unavailable(summary: &'static str, detail: impl Into<String>) -> Self {
        Self::with_state(Some(Unavailable::new("startup", summary, detail)), true)
    }

    pub fn disabled() -> Self {
        Self::with_state(
            Some(Unavailable::new("disabled", DISABLED_SUMMARY, "")),
            true,
        )
    }

    /// Whether bash is switched off on purpose.
    pub fn is_disabled(&self) -> bool {
        self.summary() == Some(DISABLED_SUMMARY)
    }

    fn with_state(unavailable: Option<Unavailable>, log: bool) -> Self {
        Self {
            inner: Arc::new(HealthInner {
                state: Mutex::new(HealthState {
                    unavailable,
                    shutting_down: false,
                    #[cfg(any(test, target_os = "linux"))]
                    next_command_id: 0,
                    active: HashMap::new(),
                }),
                drained: Notify::new(),
                became_unavailable: Notify::new(),
                log,
            }),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.inner.state().unavailable.is_none()
    }

    /// Why bash is unavailable; empty while it is ready.
    pub fn reason(&self) -> String {
        self.inner
            .state()
            .unavailable
            .as_ref()
            .map(Unavailable::reason)
            .unwrap_or_default()
    }

    /// The part of the reason that callers of bash may see; `None` while bash is ready.
    pub fn summary(&self) -> Option<&'static str> {
        self.inner
            .state()
            .unavailable
            .as_ref()
            .map(|unavailable| unavailable.summary)
    }

    /// A short name for the kind of failure and the time when it happened; `None` while bash is
    /// ready.
    pub fn failure(&self) -> Option<(&'static str, SystemTime)> {
        self.inner
            .state()
            .unavailable
            .as_ref()
            .map(|unavailable| (unavailable.category, unavailable.since))
    }

    pub fn active_command_count(&self) -> usize {
        self.inner.state().active.len()
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn register(
        &self,
        cancel: watch::Sender<bool>,
    ) -> Result<ActiveCommandLease, SupervisorError> {
        let mut state = self.inner.state();
        if let Some(unavailable) = &state.unavailable {
            return Err(SupervisorError::Unavailable(unavailable.reason()));
        }
        let command_id = state.next_command_id;
        state.next_command_id += 1;
        state.active.insert(command_id, cancel);
        Ok(ActiveCommandLease {
            command_id,
            inner: Arc::clone(&self.inner),
        })
    }

    pub(super) fn begin_shutdown(&self) {
        self.inner.state().shutting_down = true;
        self.make_unavailable(Unavailable::new("shutdown", SHUTDOWN_SUMMARY, ""));
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(super) fn latch_cleanup_failure(&self, detail: impl Into<String>) {
        self.latch(Unavailable::new("cleanup", CLEANUP_SUMMARY, detail));
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn latch_enforcement_failure(&self, detail: impl Into<String>) {
        self.latch(Unavailable::new("enforcement", ENFORCEMENT_SUMMARY, detail));
    }

    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn latch_self_check_failure(&self, detail: impl Into<String>) {
        self.latch(Unavailable::new("self_check", SELF_CHECK_SUMMARY, detail));
    }

    /// Makes bash available again. Does nothing while the runtime shuts down.
    #[cfg(target_os = "linux")]
    pub(crate) fn recover(&self) {
        let mut state = self.inner.state();
        if !state.shutting_down {
            state.unavailable = None;
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn wait_until_unavailable(&self) {
        loop {
            let became_unavailable = self.inner.became_unavailable.notified();
            if !self.is_ready() {
                return;
            }
            became_unavailable.await;
        }
    }

    #[cfg(any(test, target_os = "linux"))]
    fn latch(&self, failure: Unavailable) {
        if self.make_unavailable(failure.clone()) && self.inner.log {
            tracing::error!(
                category = failure.category,
                detail = %failure.detail,
                "bash is unavailable from now on"
            );
        }
    }

    /// Cancels all commands. Returns whether bash was ready before; the first reason is kept.
    fn make_unavailable(&self, unavailable: Unavailable) -> bool {
        let mut state = self.inner.state();
        for cancel in state.active.values() {
            let _ = cancel.send(true);
        }
        let first = state.unavailable.is_none();
        state.unavailable.get_or_insert(unavailable);
        self.inner.became_unavailable.notify_waiters();
        first
    }

    pub(crate) async fn wait_for_drain(&self) {
        loop {
            let drained = self.inner.drained.notified();
            if self.active_command_count() == 0 {
                return;
            }
            drained.await;
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
impl Drop for ActiveCommandLease {
    fn drop(&mut self) {
        let mut state = self.inner.state();
        state.active.remove(&self.command_id);
        if state.active.is_empty() {
            self.inner.drained.notify_waiters();
        }
    }
}
