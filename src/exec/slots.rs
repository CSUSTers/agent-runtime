use super::SupervisorError;
use std::{
    mem,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{sync::oneshot, time::timeout};

/// Limits how many commands run at the same time. A command starts when all limits allow it. While
/// it waits for one of them, it takes nothing away from others.
#[derive(Clone)]
pub(super) struct Slots {
    pub(super) max: usize,
    pub(super) max_per_namespace: usize,
    pub(super) queue_timeout: Duration,
    queue: Arc<Mutex<Queue>>,
}

#[derive(Default)]
struct Queue {
    running: Vec<Arc<Command>>,
    /// In the order in which they came.
    waiting: Vec<(Arc<Command>, oneshot::Sender<()>)>,
}

struct Command {
    namespace_key: String,
    background: bool,
}

/// Allows one command to run. Others can take its place when this is dropped.
pub struct CommandSlot {
    slots: Slots,
    command: Arc<Command>,
}

impl Slots {
    pub(super) fn unlimited() -> Self {
        Self {
            max: usize::MAX,
            max_per_namespace: usize::MAX,
            queue_timeout: Duration::ZERO,
            queue: Default::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) async fn acquire(
        &self,
        namespace_key: &str,
        background: bool,
    ) -> Result<CommandSlot, SupervisorError> {
        // If the caller goes away, this takes the command out of the queue.
        let slot = CommandSlot {
            slots: self.clone(),
            command: Arc::new(Command {
                namespace_key: namespace_key.to_string(),
                background,
            }),
        };
        let (start, started) = oneshot::channel();
        {
            let mut queue = self.lock();
            queue.waiting.push((Arc::clone(&slot.command), start));
            self.start_waiting(&mut queue);
        }
        if timeout(self.queue_timeout, started).await.is_ok() {
            return Ok(slot);
        }
        let message = if self.namespace_is_full(namespace_key, &self.lock().running) {
            let max = self.max_per_namespace;
            format!("this namespace has reached its limit of running commands ({max})")
        } else {
            "too many commands are running".to_string()
        };
        Err(SupervisorError::TooManyCommands(message))
    }

    fn start_waiting(&self, queue: &mut Queue) {
        for (command, start) in mem::take(&mut queue.waiting) {
            if self.may_run(&command, &queue.running) {
                queue.running.push(command);
                let _ = start.send(());
            } else {
                queue.waiting.push((command, start));
            }
        }
    }

    /// Background commands leave one slot free, unless there is only one.
    fn may_run(&self, command: &Command, running: &[Arc<Command>]) -> bool {
        let in_background = running.iter().filter(|command| command.background).count();
        running.len() < self.max
            && (!command.background || in_background < self.max.saturating_sub(1).max(1))
            && !self.namespace_is_full(&command.namespace_key, running)
    }

    fn namespace_is_full(&self, namespace_key: &str, running: &[Arc<Command>]) -> bool {
        let running = running
            .iter()
            .filter(|command| command.namespace_key == namespace_key);
        running.count() >= self.max_per_namespace
    }
}

impl Drop for CommandSlot {
    fn drop(&mut self) {
        let mut queue = self.slots.lock();
        let is_other = |command: &Arc<Command>| !Arc::ptr_eq(command, &self.command);
        queue.running.retain(is_other);
        queue.waiting.retain(|(command, _)| is_other(command));
        self.slots.start_waiting(&mut queue);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::poll;
    use std::pin::pin;
    use tokio::time::{Instant, sleep};

    const QUEUE_TIMEOUT: Duration = Duration::from_secs(30);
    const BACKGROUND: bool = true;

    fn slots(max: usize, max_per_namespace: usize) -> Slots {
        Slots {
            max,
            max_per_namespace,
            queue_timeout: QUEUE_TIMEOUT,
            ..Slots::unlimited()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn background_commands_leave_one_slot_free() {
        let slots = slots(3, 1);
        let first = slots.acquire("a", BACKGROUND).await.unwrap();
        let _second = slots.acquire("b", BACKGROUND).await.unwrap();
        let mut third = pin!(slots.acquire("c", BACKGROUND));
        assert!(poll!(&mut third).is_pending());

        // The waiting command takes no place, not even in its own namespace.
        for namespace in ["c", "d"] {
            let short = slots.acquire(namespace, false);
            assert!(short.await.is_ok(), "{namespace}");
        }
        assert!(poll!(&mut third).is_pending());
        drop(first);
        assert!(poll!(&mut third).is_ready());
    }

    #[tokio::test(start_paused = true)]
    async fn a_background_command_can_use_the_only_slot() {
        let slots = slots(1, usize::MAX);
        let _slot = slots.acquire("a", BACKGROUND).await.unwrap();
        let error = slots.acquire("b", false).await.err().unwrap();
        assert_eq!(error.to_string(), "too many commands are running");
    }

    #[tokio::test(start_paused = true)]
    async fn a_namespace_that_waits_for_its_own_limit_holds_no_slot() {
        let slots = slots(3, 1);
        let _background = slots.acquire("a", BACKGROUND).await.unwrap();
        let mut waiting = pin!(slots.acquire("a", false));
        assert!(poll!(&mut waiting).is_pending());
        // In this order, because short commands do not count for the limit of background commands.
        let _others = (
            slots.acquire("b", false).await.unwrap(),
            slots.acquire("c", BACKGROUND).await.unwrap(),
        );
        assert_eq!(
            waiting.await.err().unwrap().to_string(),
            "this namespace has reached its limit of running commands (1)"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn commands_start_in_the_order_in_which_they_came() {
        let slots = slots(2, 1);
        let running = slots.acquire("a", false).await.unwrap();
        let other = slots.acquire("b", false).await.unwrap();
        let mut second_of_a = pin!(slots.acquire("a", false));
        let mut first_of_c = pin!(slots.acquire("c", false));
        let mut first_of_d = pin!(slots.acquire("d", false));
        assert!(poll!(&mut second_of_a).is_pending());
        assert!(poll!(&mut first_of_c).is_pending());
        assert!(poll!(&mut first_of_d).is_pending());

        // The second command of `a` still has to wait for its namespace.
        drop(other);
        let _first_of_c = first_of_c.await.unwrap();
        assert!(poll!(&mut second_of_a).is_pending());
        assert!(poll!(&mut first_of_d).is_pending());
        drop(running);
        let _second_of_a = second_of_a.await.unwrap();
        assert!(poll!(&mut first_of_d).is_pending());
    }

    #[tokio::test(start_paused = true)]
    async fn the_queue_time_covers_all_limits_together() {
        let slots = slots(2, 1);
        let running = slots.acquire("a", false).await.unwrap();
        let _other = slots.acquire("b", false).await.unwrap();
        let mut next = pin!(slots.acquire("c", false));
        let mut waiting = pin!(slots.acquire("a", false));
        let started = Instant::now();
        assert!(poll!(&mut next).is_pending());
        assert!(poll!(&mut waiting).is_pending());

        sleep(QUEUE_TIMEOUT / 2).await;
        // Its namespace is free now, but `c` gets the place.
        drop(running);
        let _next = next.await.unwrap();
        let error = waiting.await.err().unwrap();
        assert_eq!(started.elapsed(), QUEUE_TIMEOUT);
        assert_eq!(error.to_string(), "too many commands are running");
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_kept_for_commands_that_are_gone() {
        let slots = slots(1, 1);
        let running = slots.acquire("a", false).await.unwrap();
        {
            let mut canceled = pin!(slots.acquire("a", false));
            assert!(poll!(&mut canceled).is_pending());
        }
        assert!(slots.acquire("b", false).await.is_err());
        assert!(slots.lock().waiting.is_empty());
        drop(running);
        assert!(slots.lock().running.is_empty());
    }
}
