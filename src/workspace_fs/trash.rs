//! Deleted directories wait below the workspace root, outside of every namespace, until a background
//! task has removed them.
use super::open_private_directory;
use crate::{AppState, remove_tree::empty_directory};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

pub(crate) const TRASH_DIRECTORY: &str = ".runtime-trash";
/// A command that keeps creating files in a deleted directory can prevent its removal until the
/// command ends.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = Duration::from_secs(30);

/// Lets one task at a time empty the trash.
#[derive(Clone, Default)]
pub struct Trash {
    emptying: Arc<Mutex<()>>,
}

impl Trash {
    /// What is left when the runtime stops is removed at the next start.
    pub(crate) fn empty_in_background(&self, state: &AppState) {
        let emptying = Arc::clone(&self.emptying);
        let root = state.workspace_root.clone();
        let shutdown = state.shutdown.clone();
        state.background_tasks.spawn(async move {
            let _turn = emptying.lock().await;
            while !shutdown.is_cancelled() {
                let (root, stop) = (root.clone(), shutdown.clone());
                let result = tokio::task::spawn_blocking(move || {
                    let start = Instant::now();
                    empty_directory(&open_private_directory(&root, TRASH_DIRECTORY)?, || {
                        stop.is_cancelled() || start.elapsed() > ATTEMPT_TIMEOUT
                    })
                })
                .await;
                match result {
                    Ok(Ok(())) => return,
                    Ok(Err(_)) if shutdown.is_cancelled() => return,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "deleted directories are not removed yet");
                    }
                    Err(error) => tracing::error!(%error, "removing deleted directories failed"),
                }
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(RETRY_DELAY) => {}
                }
            }
        });
    }
}
