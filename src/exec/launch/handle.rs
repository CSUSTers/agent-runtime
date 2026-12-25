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
        self.output().await
    }

    pub async fn cancel(mut self) -> Result<CommandOutput, SupervisorError> {
        self.cancel.send_replace(true);
        self.output().await
    }

    /// Cancels the command when `caller_drop` becomes true.
    pub async fn wait_or_caller_drop(
        mut self,
        mut caller_drop: watch::Receiver<bool>,
    ) -> Result<CommandOutput, SupervisorError> {
        tokio::select! {
            output = self.output() => return output,
            _ = caller_drop.wait_for(|gone| *gone) => {}
        }
        self.cancel().await
    }

    async fn output(&mut self) -> Result<CommandOutput, SupervisorError> {
        (&mut self.result).await.map_err(|error| {
            SupervisorError::Command(format!("command supervisor failed: {error}"))
        })?
    }
}

impl Drop for CommandHandle {
    fn drop(&mut self) {
        self.cancel.send_replace(true);
    }
}
