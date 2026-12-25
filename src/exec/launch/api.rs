use super::super::supervisor::{CommandHandle, CommandSupervisor};
use super::super::*;

impl CommandSupervisor {
    pub async fn start_command(
        &self,
        identity: CommandIdentity,
        target: ExecTarget,
        env: Vec<(String, String)>,
        timeout: Duration,
        max_output_chars: usize,
        cleanup_dir: Option<PathBuf>,
    ) -> Result<CommandHandle, SupervisorError> {
        self.start_command_with_launch(
            identity,
            target,
            move || CommandLaunch::unavailable(env).map_err(|error| error.to_string()),
            CommandOptions::new(timeout, max_output_chars),
            cleanup_dir,
        )
        .await
    }
}
