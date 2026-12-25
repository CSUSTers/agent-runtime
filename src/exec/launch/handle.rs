use super::super::supervisor::CommandHandle;
use super::super::*;

impl CommandHandle {
    /// Waits until the target runs. `false` if it never will; then the result tells why.
    pub async fn wait_until_started(&mut self) -> bool {
        (&mut self.started).await.is_ok()
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    pub async fn wait(mut self) -> Result<CommandOutput, SupervisorError> {
        let result = self
            .result
            .take()
            .expect("the result is taken only by methods that consume the handle");
        result.await.map_err(|error| {
            SupervisorError::Command(format!("command supervisor failed: {error}"))
        })?
    }

    pub async fn cancel(mut self) -> Result<CommandOutput, SupervisorError> {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(true);
        }
        self.wait().await
    }

    pub async fn wait_or_caller_drop(
        mut self,
        mut caller_drop: tokio::sync::watch::Receiver<bool>,
    ) -> Result<CommandOutput, SupervisorError> {
        let mut result = self
            .result
            .take()
            .expect("the result is taken only by methods that consume the handle");
        let completed = loop {
            if *caller_drop.borrow() {
                break None;
            }
            tokio::select! {
                completed = &mut result => break Some(completed),
                changed = caller_drop.changed() => {
                    if changed.is_err() || *caller_drop.borrow() {
                        break None;
                    }
                }
            }
        };
        let output = match completed {
            Some(output) => output,
            None => {
                if let Some(cancel) = self.cancel.take() {
                    let _ = cancel.send(true);
                }
                result.await
            }
        };
        output.map_err(|error| {
            SupervisorError::Command(format!("command supervisor failed: {error}"))
        })?
    }
}

impl Drop for CommandHandle {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(true);
        }
    }
}
