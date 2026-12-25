//! Deletes and moves. Each of them takes effect with one system call, so nobody sees a directory
//! that is half gone.
use super::{
    VirtualTarget, adjacent_temporary_name_io, file_len, io_error, open_private_directory,
    open_workspace_file_parent_nofollow, resolve_exact, trash::TRASH_DIRECTORY,
    workspace_host_path,
};
use crate::{
    AppState, CommonRequest, DeleteRequest, DeleteResponse, MoveRequest, MoveResponse,
    RuntimeError,
    error::ErrorCode,
    identity::RuntimeIdentity,
    namespace_gate::{NamespaceLease, spawn_leased_blocking},
    remove_tree::make_accessible,
};
use cap_fs_ext::{DirExt as _, MetadataExt as _};
use cap_std::fs::{Dir, Metadata};
use std::{
    ffi::{OsStr, OsString},
    io,
    path::Path,
    sync::Arc,
};

fn workspace_entry(
    state: &AppState,
    common: &CommonRequest,
    field: &str,
    path: &str,
) -> Result<Vec<OsString>, RuntimeError> {
    match resolve_exact(state, common, field, path)? {
        VirtualTarget::Skills(_) => Err(RuntimeError::new(
            ErrorCode::PathNotAllowed,
            "skills are read-only",
        )),
        VirtualTarget::Workspace(components) if components.is_empty() => Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            format!("{field} is the whole workspace; use /v1/reset to delete it"),
        )),
        VirtualTarget::Workspace(components) => Ok(components),
    }
}

pub(crate) async fn delete_path(
    state: &Arc<AppState>,
    req: &DeleteRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<DeleteResponse, RuntimeError> {
    let components = workspace_entry(state, &req.common, "path", &req.path)?;
    let host_path = workspace_host_path(state, identity.namespace_key(), &components);
    let state = Arc::clone(state);
    let recursive = req.recursive;
    spawn_leased_blocking(use_lease, move |_| {
        let key = identity.namespace_key();
        let (root, budget) = (&state.workspace_root, &state.workspace_budget);
        let open_parent = || open_workspace_file_parent_nofollow(root, key, &components, false);
        let nothing = DeleteResponse {
            ok: true,
            removed: false,
            bytes_freed: 0,
        };
        match open_parent() {
            Err(error) if error.code == ErrorCode::PathNotFound => {
                return Ok::<_, RuntimeError>(nothing);
            }
            result => result?,
        };
        let mut removed = false;
        let bytes_freed = budget.change_files(key, &[&host_path], || {
            // Opened again: before the lock was taken, another request could move the directory.
            let (parent, name) = open_parent()?;
            let metadata = match parent.symlink_metadata(&name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
                result => result.map_err(|error| io_error("delete failed", error))?,
            };
            let bytes = if metadata.is_dir() {
                if !recursive {
                    return Err(RuntimeError::new(
                        ErrorCode::WrongFileType,
                        "path is a directory; set recursive to delete it with everything in it",
                    ));
                }
                // In the trash, the background task may already be removing it.
                let directory = parent.open_dir_nofollow(&name);
                let bytes = budget.tree_size(key.as_ref(), directory, host_path.clone());
                move_to_trash(root, &parent, &name, &metadata)
                    .map_err(|error| io_error("delete failed", error))?;
                bytes
            } else {
                parent
                    .remove_file(&name)
                    .map_err(|error| io_error("delete failed", error))?;
                file_len(&metadata)
            };
            removed = true;
            Ok(bytes)
        })?;
        if removed && recursive {
            // Here, because this also runs to the end when the client is gone.
            state.trash.empty_in_background(&state);
        }
        Ok(DeleteResponse {
            removed,
            bytes_freed,
            ..nothing
        })
    })
    .await
    .map_err(|error| RuntimeError::internal("delete task failed", error))?
}

fn move_to_trash(root: &Path, parent: &Dir, name: &OsStr, metadata: &Metadata) -> io::Result<()> {
    let trash = open_private_directory(root, TRASH_DIRECTORY)?;
    // Random, so nothing can be replaced. Not every file system can make sure of that itself.
    let new_name = adjacent_temporary_name_io(OsStr::new(""))?;
    rename(parent, name, metadata, &trash, &new_name, true)
}

pub(crate) async fn move_path(
    state: &AppState,
    req: &MoveRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<MoveResponse, RuntimeError> {
    let from = workspace_entry(state, &req.common, "from", &req.from)?;
    let to = workspace_entry(state, &req.common, "to", &req.to)?;
    if to.starts_with(&from) {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "to is the same path as from, or below it",
        ));
    }
    let host_paths =
        [&from, &to].map(|path| workspace_host_path(state, identity.namespace_key(), path));
    let root = state.workspace_root.clone();
    let budget = state.workspace_budget.clone();
    let overwrite = req.overwrite;
    spawn_leased_blocking(use_lease, move |_| {
        let key = identity.namespace_key();
        // Also makes sure that the namespace exists.
        open_workspace_file_parent_nofollow(&root, key, &from, false)?;
        let mut replaced = false;
        budget.change_files(key, &host_paths.each_ref().map(|path| &**path), || {
            let old = move_entry(&root, key, &from, &to, overwrite)?;
            replaced = old.is_some();
            Ok(old.as_ref().map_or(0, file_len))
        })?;
        Ok(MoveResponse { ok: true, replaced })
    })
    .await
    .map_err(|error| RuntimeError::internal("move task failed", error))?
}

/// Returns the metadata of the file that was replaced.
fn move_entry(
    root: &Path,
    key: &str,
    from: &[OsString],
    to: &[OsString],
    overwrite: bool,
) -> Result<Option<Metadata>, RuntimeError> {
    let failed = |error| io_error("move failed", error);
    let (from_parent, from) = open_workspace_file_parent_nofollow(root, key, from, false)?;
    let metadata = from_parent.symlink_metadata(&from).map_err(failed)?;
    let (to_parent, to) = open_workspace_file_parent_nofollow(root, key, to, true)?;
    let old = match to_parent.symlink_metadata(&to) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        result => Some(result.map_err(failed)?),
    };
    let replace = overwrite && !metadata.is_dir();
    if old
        .as_ref()
        .is_some_and(|old| (old.dev(), old.ino()) == (metadata.dev(), metadata.ino()))
        && replace
    {
        // Two names of one file. The system call would keep both.
        from_parent.remove_file(&from).map_err(failed)?;
        return Ok(old);
    }
    match rename(&from_parent, &from, &metadata, &to_parent, &to, replace) {
        Ok(()) => Ok(old),
        Err(error) if is_occupied(&error) => Err(RuntimeError::new(
            ErrorCode::DestinationExists,
            if overwrite {
                "to exists already, and directories are neither replaced nor put in place of a file"
            } else {
                "to exists already; set overwrite to replace a file"
            },
        )),
        Err(error) if !replace && is_unsupported(&error) => Err(RuntimeError::internal(
            "move failed: the file system of the workspace cannot rename without overwriting; \
             files can be moved with overwrite",
            error,
        )),
        Err(error) => Err(failed(error)),
    }
}

fn is_occupied(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::AlreadyExists
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::DirectoryNotEmpty
    )
}

fn is_unsupported(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    )
}

/// A directory can only get another parent if its owner may write to it. If not, it gets this
/// permission for the moment.
fn rename(
    from_parent: &Dir,
    from: &OsStr,
    metadata: &Metadata,
    to_parent: &Dir,
    to: &OsStr,
    replace: bool,
) -> io::Result<()> {
    let rename = || {
        if replace {
            from_parent.rename(from, to_parent, to)
        } else {
            rename_without_replacing(from_parent, from, to_parent, to)
        }
    };
    let result = rename();
    if !metadata.is_dir()
        || !matches!(&result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied)
    {
        return result;
    }
    make_accessible(from_parent, from)?;
    let result = rename();
    let (parent, name) = match result {
        Ok(()) => (to_parent, to),
        Err(_) => (from_parent, from),
    };
    let _ = parent.set_permissions(name, metadata.permissions());
    result
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_without_replacing(
    from_parent: &Dir,
    from: &OsStr,
    to_parent: &Dir,
    to: &OsStr,
) -> io::Result<()> {
    use rustix::fs::{RenameFlags, renameat_with};

    renameat_with(from_parent, from, to_parent, to, RenameFlags::NOREPLACE)?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_without_replacing(
    from_parent: &Dir,
    from: &OsStr,
    to_parent: &Dir,
    to: &OsStr,
) -> io::Result<()> {
    if to_parent.symlink_metadata(to).is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    from_parent.rename(from, to_parent, to)
}
