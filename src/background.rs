//! Commands that do not depend on the connection of the request that started them.

use crate::{
    AppState, BashRequest, RuntimeError,
    bash::{CancelOnDrop, count_command, new_command_id, start_command},
    cgroup::CommandUsage,
    error::ErrorCode,
    exec::{
        CommandOptions, CommandOutput, LiveOutput, NewOutput, OutputCursor, OutputMode,
        Termination, without_partial_end,
    },
    http::{append_trace, trace_record},
    identity::RuntimeIdentity,
    namespace_gate::NamespaceLease,
};
use serde::Serialize;
use std::{
    future::pending,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWriteExt as _,
    process::ChildStdin,
    sync::{oneshot, watch},
    time::{sleep, sleep_until, timeout_at},
};

/// A pipe takes a write of at most this size completely or not at all.
const PIPE_BUF: usize = 4096;
const MAX_SHOWN_COMMAND_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecLimits {
    /// Execs of one namespace that have not ended.
    pub max_per_namespace: usize,
    /// The longest timeout, and the one of requests that do not name one.
    pub timeout: Duration,
    /// An exec whose output nobody reads and whose input nobody writes is stopped after this time.
    pub idle_timeout: Option<Duration>,
    pub output_bytes: usize,
    /// How long an exec can still be read after its end.
    pub retention: Duration,
    /// Ended execs of all namespaces together. The one that ended first is removed first.
    pub max_ended: usize,
}

impl Default for ExecLimits {
    fn default() -> Self {
        Self {
            max_per_namespace: 2,
            timeout: Duration::from_secs(3600),
            idle_timeout: Some(Duration::from_secs(600)),
            output_bytes: 1024 * 1024,
            retention: Duration::from_secs(300),
            max_ended: 64,
        }
    }
}

impl ExecLimits {
    /// The most memory that the output of ended execs needs.
    pub fn ended_output_bytes(&self) -> u64 {
        (self.max_ended as u64).saturating_mul(self.output_bytes as u64)
    }
}

#[derive(Clone, Default)]
pub struct BackgroundExecs {
    pub(crate) limits: ExecLimits,
    execs: Arc<Mutex<Vec<Arc<Exec>>>>,
}

pub(crate) struct Exec {
    id: String,
    namespace_key: String,
    /// The first characters.
    command: String,
    /// Its readers are also woken when the exec ends.
    output: Arc<LiveOutput>,
    /// How far [`Self::read_new_output`] has come.
    position: tokio::sync::Mutex<OutputCursor>,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    cancel: watch::Sender<bool>,
    stop_reason: OnceLock<Termination>,
    progress: Mutex<Progress>,
}

struct Progress {
    /// Set when the process was created. Until then nobody else sees this exec.
    started: Option<Started>,
    used_until: tokio::time::Instant,
    end: Option<End>,
}

#[derive(Clone)]
struct Started {
    at: Instant,
    timeout: Duration,
    fetch_policy: String,
}

#[derive(Clone, Copy)]
struct End {
    at: Instant,
    /// `None` if the runtime itself has failed.
    termination: Option<Termination>,
    usage: CommandUsage,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct ExecStatus {
    pub(crate) exec_id: String,
    state: &'static str,
    duration_ms: u64,
    pub(crate) timeout_ms: u64,
    fetch_policy: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) termination: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) signal: Option<i32>,
    #[serde(flatten)]
    usage: CommandUsage,
}

#[derive(Debug, Serialize)]
pub(crate) struct ListedExec {
    #[serde(flatten)]
    status: ExecStatus,
    command: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct StdinResponse {
    bytes_written: usize,
    /// The input is closed now.
    eof: bool,
}

impl BackgroundExecs {
    pub fn new(limits: ExecLimits) -> Self {
        Self {
            limits,
            execs: Default::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Arc<Exec>>> {
        self.execs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts a command and returns when it runs. It goes on when the caller is gone afterwards.
    pub(crate) async fn create(
        &self,
        state: &AppState,
        req: BashRequest,
        stdin: bool,
        identity: RuntimeIdentity,
        lease: NamespaceLease,
    ) -> Result<ExecStatus, RuntimeError> {
        let id = new_command_id()?;
        let exec = self.register(id, identity.namespace_key(), &req.command)?;
        let mut caller = CancelOnDrop::new(exec.cancel.clone());
        let (created, wait_until_created) = oneshot::channel();
        tokio::spawn(run(
            state.clone(),
            req,
            stdin,
            identity,
            lease,
            Arc::clone(&exec),
            created,
        ));
        let result = wait_until_created
            .await
            .map_err(|error| RuntimeError::internal("exec owner failed", error))?;
        caller.disarm();
        result.map(|()| exec.status())
    }

    fn register(
        &self,
        id: String,
        namespace_key: &str,
        command: &str,
    ) -> Result<Arc<Exec>, RuntimeError> {
        let mut execs = self.lock();
        let running = execs
            .iter()
            .filter(|exec| exec.namespace_key == namespace_key && exec.ended().is_none())
            .count();
        if running >= self.limits.max_per_namespace {
            return Err(RuntimeError::new(
                ErrorCode::TooManyExecs,
                format!("{running} execs of this namespace are running, which is the limit"),
            ));
        }
        let exec = Arc::new(Exec {
            id,
            namespace_key: namespace_key.to_string(),
            command: command.chars().take(MAX_SHOWN_COMMAND_CHARS).collect(),
            output: Arc::new(LiveOutput::new(self.limits.output_bytes)),
            position: Default::default(),
            stdin: Default::default(),
            cancel: watch::Sender::new(false),
            stop_reason: OnceLock::new(),
            progress: Mutex::new(Progress {
                started: None,
                used_until: tokio::time::Instant::now(),
                end: None,
            }),
        });
        execs.push(Arc::clone(&exec));
        Ok(exec)
    }

    pub(crate) fn get(&self, id: &str, namespace_key: &str) -> Result<Arc<Exec>, RuntimeError> {
        self.lock()
            .iter()
            .find(|exec| exec.id == id && exec.namespace_key == namespace_key && exec.has_started())
            .cloned()
            .ok_or_else(|| RuntimeError::new(ErrorCode::ExecNotFound, "exec does not exist"))
    }

    pub(crate) fn list(&self, namespace_key: &str) -> Vec<ListedExec> {
        self.lock()
            .iter()
            .filter(|exec| exec.namespace_key == namespace_key && exec.has_started())
            .map(|exec| ListedExec {
                status: exec.status(),
                command: exec.command.clone(),
            })
            .collect()
    }

    pub(crate) fn running_ids(&self, namespace_key: &str) -> Vec<String> {
        self.lock()
            .iter()
            .filter(|exec| {
                exec.namespace_key == namespace_key && exec.has_started() && exec.ended().is_none()
            })
            .map(|exec| exec.id.clone())
            .collect()
    }

    pub(crate) fn stop_all(&self, namespace_key: &str) {
        for exec in self.lock().iter() {
            if exec.namespace_key == namespace_key {
                exec.stop(Termination::Stopped);
            }
        }
    }

    /// Removes the execs of a namespace that is being reset. All of them have ended.
    pub(crate) fn forget(&self, namespace_key: &str) {
        self.lock()
            .retain(|exec| exec.namespace_key != namespace_key);
    }

    /// The number of execs that are running, and of those that have ended and can still be read.
    pub(crate) fn count(&self) -> (usize, usize) {
        let execs = self.lock();
        let ended = execs.iter().filter(|exec| exec.ended().is_some()).count();
        (execs.len() - ended, ended)
    }

    fn remove(&self, id: &str) {
        self.lock().retain(|exec| exec.id != id);
    }

    /// The caller gets the error, and nobody else has seen this exec.
    fn give_up(
        &self,
        exec: &Arc<Exec>,
        created: oneshot::Sender<Result<(), RuntimeError>>,
        error: RuntimeError,
    ) {
        self.remove(&exec.id);
        exec.end(None, CommandUsage::default());
        let _ = created.send(Err(error));
    }

    fn remove_oldest_ended(&self) {
        let mut execs = self.lock();
        let mut ended = execs
            .iter()
            .filter_map(|exec| exec.ended().map(|end| end.at))
            .collect::<Vec<_>>();
        if ended.len() > self.limits.max_ended {
            ended.sort_unstable();
            let newest_removed = ended[ended.len() - self.limits.max_ended - 1];
            execs.retain(|exec| exec.ended().is_none_or(|end| end.at > newest_removed));
        }
    }

    /// Waits until the end of every exec has been recorded. The commands must have been canceled.
    pub async fn wait_until_ended(&self) {
        let execs = self.lock().clone();
        for exec in execs {
            exec.wait_for_end().await;
        }
    }
}

async fn run(
    state: AppState,
    req: BashRequest,
    stdin: bool,
    identity: RuntimeIdentity,
    lease: NamespaceLease,
    exec: Arc<Exec>,
    created: oneshot::Sender<Result<(), RuntimeError>>,
) {
    let limits = state.execs.limits;
    let canceled = exec.cancel.subscribe();
    let options = CommandOptions {
        timeout: limits.timeout,
        output: OutputMode::Live(Arc::clone(&exec.output)),
        stdin,
        background: true,
    };
    let id = exec.id.clone();
    let command = start_command(&state, &req, &identity, id, canceled.clone(), options);
    let mut command = match command.await {
        Ok(command) => command,
        Err(error) => {
            // Only a reset stops an exec that nobody can see yet.
            let error = exec.stop_reason.get().map_or(error, |_| {
                RuntimeError::new(ErrorCode::ResetInProgress, "namespace is being reset")
            });
            return state.execs.give_up(&exec, created, error);
        }
    };
    *exec.stdin.lock().await = command.handle.take_stdin();
    let runs = command.wait_until_started(canceled.clone()).await;
    let started = Started {
        at: command.started,
        timeout: command.timeout,
        fetch_policy: command.fetch_policy.clone(),
    };
    let mut created = Some(created);
    if runs {
        // Nobody could use it while it was in the queue.
        exec.keep_for(Duration::ZERO);
        exec.progress().started = Some(started.clone());
        let _ = created.take().map(|created| created.send(Ok(())));
    }
    let result = {
        let mut end = pin!(command.wait(&state, canceled));
        tokio::select! {
            result = &mut end => result,
            () = exec.wait_until_idle(limits.idle_timeout) => {
                exec.stop(Termination::IdleTimeout);
                end.await
            }
        }
    };
    state.last_use.record(&state, &identity, &lease).await;
    // Whoever sees the end of the exec can reset the namespace.
    drop(lease);
    let result = match (result, created.take()) {
        (Err(error), Some(created)) => return state.execs.give_up(&exec, created, error),
        (result, unanswered) => {
            created = unanswered;
            result
        }
    };
    let error = result.as_ref().err();
    let termination = result.as_ref().ok().map(|output| exec.termination(output));
    let usage = result
        .as_ref()
        .map(|output| output.usage)
        .unwrap_or_default();
    count_command(&state, termination);
    let truncated = exec.output.has_dropped_bytes();
    let mut record = trace_record(&identity, "exec_end", started.at, error, truncated);
    record.command_id_hash = Some(crate::hash(&exec.id));
    record.exit_code = termination.map(Termination::exit_code);
    record.termination = termination.map(|termination| termination.as_str().to_string());
    record.usage = usage;
    append_trace(&state, record, error).await;

    exec.progress().started = Some(started);
    exec.end(termination, usage);
    let _ = created.map(|created| created.send(Ok(())));
    state.execs.remove_oldest_ended();
    exec.stdin.lock().await.take();
    // An own task, because this one still has the output and the request.
    let (execs, id) = (state.execs.clone(), exec.id.clone());
    tokio::spawn(async move {
        sleep(limits.retention).await;
        execs.remove(&id);
    });
}

impl Exec {
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_started(&self) -> bool {
        self.progress().started.is_some()
    }

    fn ended(&self) -> Option<End> {
        self.progress().end
    }

    fn end(&self, termination: Option<Termination>, usage: CommandUsage) {
        self.progress().end = Some(End {
            at: Instant::now(),
            termination,
            usage,
        });
        self.output.wake_readers();
    }

    fn status(&self) -> ExecStatus {
        let progress = self.progress();
        let started = progress
            .started
            .as_ref()
            .expect("only execs that have started are shown");
        let end = progress.end;
        let duration = end.map_or_else(Instant::now, |end| end.at) - started.at;
        let termination = end.and_then(|end| end.termination);
        ExecStatus {
            exec_id: self.id.clone(),
            state: if end.is_some() { "exited" } else { "running" },
            duration_ms: duration.as_millis() as u64,
            timeout_ms: started.timeout.as_millis() as u64,
            fetch_policy: started.fetch_policy.clone(),
            termination: end.map(|_| termination.map_or("error", Termination::as_str)),
            exit_code: end.map(|_| termination.map_or(-1, Termination::exit_code)),
            signal: termination.and_then(Termination::signal),
            usage: end.map(|end| end.usage).unwrap_or_default(),
        }
    }

    /// The first reason counts.
    fn stop(&self, reason: Termination) {
        let _ = self.stop_reason.set(reason);
        self.cancel.send_replace(true);
    }

    fn termination(&self, output: &CommandOutput) -> Termination {
        match (output.termination, self.stop_reason.get()) {
            (Termination::Canceled, Some(reason)) => *reason,
            (termination, _) => termination,
        }
    }

    async fn wait_for_end(&self) {
        let mut changed = self.output.subscribe();
        while self.ended().is_none() {
            // The sender lives as long as this exec.
            let _ = changed.changed().await;
        }
    }

    /// Shows that somebody uses the exec now and waits for it at most this long.
    fn keep_for(&self, wait: Duration) {
        let mut progress = self.progress();
        progress.used_until = progress.used_until.max(tokio::time::Instant::now() + wait);
    }

    async fn wait_until_idle(&self, idle_timeout: Option<Duration>) {
        let Some(idle_timeout) = idle_timeout else {
            return pending().await;
        };
        loop {
            let idle_at = self.progress().used_until + idle_timeout;
            if idle_at <= tokio::time::Instant::now() {
                return;
            }
            sleep_until(idle_at).await;
        }
    }

    /// Kills all processes and returns after everything has been cleaned up.
    pub(crate) async fn stop_and_wait(&self) -> ExecStatus {
        self.stop(Termination::Stopped);
        self.wait_for_end().await;
        self.status()
    }

    /// Waits until there is something behind the cursor or the exec has ended. If the status says
    /// that it has ended, the output is complete.
    pub(crate) async fn read_output(
        &self,
        cursor: OutputCursor,
        whole_characters: bool,
        wait: Duration,
    ) -> Result<(ExecStatus, NewOutput), RuntimeError> {
        self.keep_for(wait);
        let deadline = tokio::time::Instant::now() + wait;
        let mut changed = self.output.subscribe();
        loop {
            let status = self.status();
            let has_ended = status.termination.is_some();
            let output = self
                .output
                .read(cursor, whole_characters, has_ended)
                .ok_or_else(|| {
                    RuntimeError::new(
                        ErrorCode::InvalidArgument,
                        "cursor is behind the end of the output",
                    )
                })?;
            if has_ended
                || !output.chunks.is_empty()
                || output.dropped_bytes > 0
                || timeout_at(deadline, changed.changed()).await.is_err()
            {
                return Ok((status, output));
            }
        }
    }

    /// Waits like [`Self::read_output`] for text that this method has not returned yet. Returns at
    /// most `limit` bytes of it, and whether there is more.
    pub(crate) async fn read_new_output(
        &self,
        limit: usize,
        wait: Duration,
    ) -> Result<(ExecStatus, NewOutput, bool), RuntimeError> {
        // Held while waiting, so that two calls at once do not return the same output.
        let mut position = self.position.lock().await;
        let (status, mut output) = self.read_output(*position, true, wait).await?;
        let has_more = output.truncate(limit);
        *position = output.next;
        Ok((status, output, has_more))
    }

    /// Writes as much as the pipe accepts in time. The number of written bytes never ends within a
    /// character.
    pub(crate) async fn write_stdin(
        &self,
        data: &[u8],
        eof: bool,
        wait: Duration,
    ) -> Result<StdinResponse, RuntimeError> {
        self.keep_for(wait);
        let deadline = tokio::time::Instant::now() + wait;
        let Ok(mut stdin) = timeout_at(deadline, self.stdin.lock()).await else {
            return Ok(StdinResponse {
                bytes_written: 0,
                eof: false,
            });
        };
        if self.ended().is_some() {
            return Err(RuntimeError::new(
                ErrorCode::ExecExited,
                "exec has already ended",
            ));
        }
        let closed = || {
            RuntimeError::new(
                ErrorCode::StdinClosed,
                "standard input of the exec is not open",
            )
        };
        let pipe = stdin.as_mut().ok_or_else(closed)?;
        let mut written = 0;
        let mut is_broken = false;
        while written < data.len() && !is_broken {
            let rest = &data[written..];
            let next = match rest.get(..PIPE_BUF) {
                Some(next) => without_partial_end(next),
                None => rest,
            };
            match timeout_at(deadline, pipe.write(next)).await {
                Ok(Ok(count)) => written += count,
                Ok(Err(_)) => is_broken = true,
                Err(_) => break,
            }
        }
        if is_broken || (eof && written == data.len()) {
            stdin.take();
        }
        if is_broken && written == 0 {
            return Err(closed());
        }
        Ok(StdinResponse {
            bytes_written: written,
            eof: stdin.is_none(),
        })
    }
}
