use super::super::*;

pub(crate) async fn cleanup_directory(directory: Option<&Path>) -> io::Result<()> {
    let Some(directory) = directory else {
        return Ok(());
    };
    let directory = directory.to_path_buf();
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        make_owner_dirs_removable(&directory);
        match std::fs::remove_dir_all(&directory) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(unix)]
fn make_owner_dirs_removable(root: &Path) {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let euid = rustix::process::geteuid().as_raw();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(metadata) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        let mode = metadata.mode();
        if metadata.uid() == euid && (mode & 0o700) != 0o700 {
            let _ = std::fs::set_permissions(
                &dir,
                std::fs::Permissions::from_mode((mode & 0o7777) | 0o700),
            );
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let child = entry.path();
            if let Ok(child_meta) = std::fs::symlink_metadata(&child)
                && !child_meta.file_type().is_symlink()
                && child_meta.is_dir()
            {
                stack.push(child);
            }
        }
    }
}

#[cfg(unix)]
pub(in crate::exec) fn cleanup_command_process_group(child_id: Option<u32>) -> Result<(), String> {
    use rustix::{
        io::Errno,
        process::{Pid, Signal, kill_process_group},
    };

    let Some(child_id) = child_id else {
        return Ok(());
    };
    let child_id = i32::try_from(child_id)
        .map_err(|_| format!("command process id {child_id} exceeds i32"))?;
    let pid = Pid::from_raw(child_id)
        .ok_or_else(|| format!("command process id {child_id} is not positive"))?;
    match kill_process_group(pid, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        #[cfg(target_os = "macos")]
        Err(Errno::PERM) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

#[cfg(not(unix))]
pub(in crate::exec) fn cleanup_command_process_group(_child_id: Option<u32>) -> Result<(), String> {
    Ok(())
}
