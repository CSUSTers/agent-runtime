use super::{CommandBindingPhase, RuntimeFetchProxyError, output_error};
use crate::{
    identity::namespace_storage_key,
    workspace_budget::{ReplaceReservation, WorkspaceBudget},
    workspace_fs::create_temporary_file,
};
use cap_std::fs::Dir;
use std::{
    ffi::OsString,
    io::{self, Write as _},
    path::Path,
    sync::{Arc, Mutex},
};

mod path;
pub(super) use path::validate_workspace_output_path;
use path::{open_output_parent_nofollow, reject_cap_destination};

pub struct OutputCommitGuard {
    phase: Arc<Mutex<CommandBindingPhase>>,
    parent: Dir,
    destination_name: OsString,
    file: Option<cap_std::fs::File>,
    // Released after `drop` has removed the temporary file.
    reservation: ReplaceReservation,
    total: u64,
    committed: bool,
    directory_sync: Arc<DirectorySync>,
}

type DirectorySync = dyn Fn(&Dir) -> io::Result<()> + Send + Sync;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputCommitOutcome {
    Committed,
}

impl OutputCommitGuard {
    pub fn new(
        workspace_root: &Path,
        namespace: &str,
        output_path: &str,
        budget: &WorkspaceBudget,
        phase: Arc<Mutex<CommandBindingPhase>>,
    ) -> Result<Self, RuntimeFetchProxyError> {
        Self::with_namespace_key(
            workspace_root,
            &namespace_storage_key(namespace),
            output_path,
            budget,
            phase,
        )
    }

    pub(crate) fn with_namespace_key(
        workspace_root: &Path,
        namespace_key: &str,
        output_path: &str,
        budget: &WorkspaceBudget,
        phase: Arc<Mutex<CommandBindingPhase>>,
    ) -> Result<Self, RuntimeFetchProxyError> {
        Self::new_inner(
            workspace_root,
            namespace_key,
            output_path,
            budget,
            phase,
            Arc::new(crate::workspace_fs::sync_cap_directory),
        )
    }

    fn new_inner(
        workspace_root: &Path,
        namespace_key: &str,
        output_path: &str,
        budget: &WorkspaceBudget,
        phase: Arc<Mutex<CommandBindingPhase>>,
        directory_sync: Arc<DirectorySync>,
    ) -> Result<Self, RuntimeFetchProxyError> {
        let relative = validate_workspace_output_path(output_path)?;
        let destination = workspace_root.join(namespace_key).join(&relative);
        let reservation = budget
            .begin_replace(&destination)
            .map_err(|error| RuntimeFetchProxyError::policy(error.to_string()))?;
        let (parent, destination_name) =
            open_output_parent_nofollow(workspace_root, namespace_key, &relative)?;
        let old = reject_cap_destination(&parent, &destination_name)?;
        let file = create_temporary_file(&parent, reservation.temporary_name(), old.as_ref())
            .map_err(output_error)?;
        Ok(Self {
            phase,
            reservation,
            parent,
            destination_name,
            file: Some(file),
            total: 0,
            committed: false,
            directory_sync,
        })
    }

    pub fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), RuntimeFetchProxyError> {
        self.total = self
            .total
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| RuntimeFetchProxyError::new("output length overflow"))?;
        self.reservation
            .reserve_total(self.total)
            .map_err(|error| RuntimeFetchProxyError::policy(error.to_string()))?;
        self.file
            .as_mut()
            .ok_or_else(|| RuntimeFetchProxyError::new("output temporary file is unavailable"))?
            .write_all(bytes)
            .map_err(output_error)?;
        self.reservation.written(bytes.len() as u64);
        Ok(())
    }

    pub fn commit_if_active(mut self) -> Result<OutputCommitOutcome, RuntimeFetchProxyError> {
        let file = self
            .file
            .take()
            .ok_or_else(|| RuntimeFetchProxyError::new("output temporary file is unavailable"))?;
        file.sync_all().map_err(output_error)?;
        drop(file);
        let temporary_name = self.reservation.temporary_name().to_os_string();
        // `commit` can wait for a measurement of the namespace, so the phase is locked inside:
        // the end of the command needs that lock too.
        self.reservation.commit(|| {
            let phase = self
                .phase
                .lock()
                .map_err(|_| RuntimeFetchProxyError::new("command binding phase is poisoned"))?;
            if *phase != CommandBindingPhase::Active {
                return Err(RuntimeFetchProxyError::policy(
                    "command binding was revoked before output commit",
                ));
            }
            reject_cap_destination(&self.parent, &self.destination_name)?;
            self.parent
                .rename(
                    Path::new(&temporary_name),
                    &self.parent,
                    Path::new(&self.destination_name),
                )
                .map_err(output_error)
        })?;
        self.committed = true;
        // The file is complete and visible. Some file systems cannot sync a directory at all.
        if let Err(error) = (self.directory_sync)(&self.parent) {
            tracing::warn!(%error, "workspace output directory sync failed after committed rename");
        }
        Ok(OutputCommitOutcome::Committed)
    }
}

impl Drop for OutputCommitGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.file.take();
            let _ = self
                .parent
                .remove_file(Path::new(self.reservation.temporary_name()));
        }
    }
}

#[cfg(test)]
mod tests;
