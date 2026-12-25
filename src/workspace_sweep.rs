//! Removes what the previous process left behind when it was killed.
use crate::{
    remove_tree::empty_directory,
    workspace_budget::WorkspaceBudget,
    workspace_fs::{
        JAILS_DIRECTORY, TRASH_DIRECTORY, is_temporary_name, open_private_directory,
        open_workspace_file_parent_nofollow,
    },
    workspaces::sweep_metadata,
};
use std::{ffi::OsString, fs::File, io, path::Path, time::Duration};
use walkdir::WalkDir;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Removed {
    files: u64,
    bytes: u64,
}

/// Removes old command directories, deleted directories, unfinished uploads and the metadata of
/// missing workspaces, and then measures the workspaces. Call it before requests are accepted, and
/// after the commands of the previous process were killed.
///
/// Returns the lock of the root, which shows other runtimes that this one uses it. When another one
/// has it, this returns `None` and removes nothing.
pub async fn sweep(budget: &WorkspaceBudget) -> Option<File> {
    let lock = lock_root(budget.root());
    if let Err(error) = &lock {
        tracing::warn!(%error, "the workspace root is locked, probably by another runtime; two runtimes must not share it; leftovers are not removed");
    } else {
        let root = budget.root().to_path_buf();
        let (commands, trash, uploads) = tokio::task::spawn_blocking(move || {
            if let Err(error) = sweep_metadata(&root) {
                tracing::warn!(%error, "metadata of missing workspaces could not be removed");
            }
            (
                empty_reserved_directory(&root, JAILS_DIRECTORY),
                empty_reserved_directory(&root, TRASH_DIRECTORY),
                sweep_uploads(&root),
            )
        })
        .await
        .unwrap_or_default();
        tracing::info!(
            command_files = commands.files,
            command_bytes = commands.bytes,
            deleted_files = trash.files,
            deleted_bytes = trash.bytes,
            upload_files = uploads.files,
            upload_bytes = uploads.bytes,
            "removed leftovers of the previous process"
        );
    }
    let budget = budget.clone();
    let _ = tokio::task::spawn_blocking(move || budget.measure()).await;
    lock.ok()
}

/// Waits until the other runtime has ended, and returns the lock. It is too late to sweep then,
/// because this runtime has uploads and commands of its own.
pub async fn wait_for_lock(root: &Path) -> File {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        if let Ok(lock) = lock_root(root) {
            tracing::info!("no other runtime uses the workspace root any more");
            return lock;
        }
    }
}

/// The kernel releases the lock when the process ends.
#[cfg(unix)]
fn lock_root(root: &Path) -> io::Result<File> {
    use rustix::fs::{FlockOperation, flock};

    let root = File::open(root)?;
    flock(&root, FlockOperation::NonBlockingLockExclusive)?;
    Ok(root)
}

#[cfg(not(unix))]
fn lock_root(root: &Path) -> io::Result<File> {
    File::open(root)
}

/// Also creates the directory, so that something can be moved to the trash when the file system is
/// full.
fn empty_reserved_directory(root: &Path, name: &str) -> Removed {
    let found = files_below(&root.join(name));
    let result = open_private_directory(root, name)
        .and_then(|directory| empty_directory(&directory, || false));
    match result {
        Ok(()) => found,
        Err(error) => {
            tracing::warn!(%error, directory = name, "leftovers could not be removed");
            Removed::default()
        }
    }
}

/// For the log. Directories without read permission are not counted.
fn files_below(path: &Path) -> Removed {
    let mut found = Removed::default();
    for entry in WalkDir::new(path).follow_root_links(false) {
        if let Ok(entry) = entry
            && entry.file_type().is_file()
            && let Ok(metadata) = entry.metadata()
        {
            found.files += 1;
            found.bytes += metadata.len();
        }
    }
    found
}

fn sweep_uploads(root: &Path) -> Removed {
    let mut removed = Removed::default();
    let entries = WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() != 1
                || !entry
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b".runtime-")
        })
        .flatten();
    for entry in entries {
        if !entry.file_type().is_file() || !is_temporary_name(entry.file_name()) {
            continue;
        }
        match remove_upload(root, entry.path()) {
            Ok(bytes) => {
                removed.files += 1;
                removed.bytes += bytes;
            }
            Err(error) => tracing::warn!(%error, "an unfinished upload could not be removed"),
        }
    }
    removed
}

/// Opens the path again without following links: commands of the previous process may still be
/// running when their cgroup could not be cleaned up.
fn remove_upload(root: &Path, path: &Path) -> io::Result<u64> {
    let components = path
        .strip_prefix(root)
        .map_err(io::Error::other)?
        .iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
    let [namespace, components @ ..] = components.as_slice() else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let (parent, name) =
        open_workspace_file_parent_nofollow(root, &namespace.to_string_lossy(), components, false)
            .map_err(|error| io::Error::other(error.message))?;
    let metadata = parent.symlink_metadata(&name)?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    parent.remove_file(&name)?;
    Ok(metadata.len())
}
