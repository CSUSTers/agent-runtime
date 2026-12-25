use super::{FetchError, FetchErrorKind};
use std::{
    fs::File,
    os::unix::fs::OpenOptionsExt as _,
    path::{Component, Path, PathBuf},
};

const WORKSPACE_ROOT: &str = "/workspace";

pub(crate) struct InputFile {
    pub file: File,
    pub len: u64,
    pub name: String,
}

/// The command may upload whatever it can read. It could pipe the same file into stdin.
pub(crate) fn open_input(path: &Path) -> Result<InputFile, FetchError> {
    let path = Path::new(WORKSPACE_ROOT).join(path);
    let name = path
        .file_name()
        .ok_or_else(|| policy("path must name a file"))?;
    // Opening a pipe without NONBLOCK waits for a writer.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)
        .map_err(|error| policy(format!("input path cannot be opened: {error}")))?;
    let metadata = file
        .metadata()
        .map_err(|error| policy(format!("input path cannot be inspected: {error}")))?;
    if !metadata.is_file() {
        return Err(policy("input path is not a regular file"));
    }
    Ok(InputFile {
        len: metadata.len(),
        name: name.to_string_lossy().into_owned(),
        file,
    })
}

pub(crate) fn normalize_output_path(path: &Path) -> Result<String, FetchError> {
    let path = resolve_workspace_path(path)?;
    let path = path
        .to_str()
        .ok_or_else(|| policy("output path must be valid UTF-8"))?;
    // The runtime ignores such a request without an answer.
    if path.contains('\\') {
        return Err(policy("output path must not contain a backslash"));
    }
    Ok(path.to_string())
}

fn resolve_workspace_path(path: &Path) -> Result<PathBuf, FetchError> {
    if path.as_os_str().is_empty() {
        return Err(policy("workspace path is empty"));
    }
    let workspace = Path::new(WORKSPACE_ROOT);
    let relative = if path.is_absolute() {
        path.strip_prefix(workspace)
            .map_err(|_| policy("absolute paths must be under /workspace"))?
    } else {
        path
    };
    let mut candidate = workspace.to_path_buf();
    let mut has_file_name = false;
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                candidate.push(name);
                has_file_name = true;
            }
            Component::CurDir => {}
            _ => return Err(policy("path traversal is not allowed")),
        }
    }
    if !has_file_name {
        return Err(policy("path must name a file"));
    }
    Ok(candidate)
}

fn policy(message: impl Into<String>) -> FetchError {
    FetchError::new(FetchErrorKind::Policy, message)
}
