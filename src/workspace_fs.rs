use crate::{
    AppState, CommonRequest, EditRequest, GrepRequest, ReadBytesRequest, ReadRequest, ResetRequest,
    ResetResponse, RuntimeError, TextResponse, WriteBytesResponse, WriteRequest,
    error::ErrorCode,
    identity::RuntimeIdentity,
    namespace_gate::{NamespaceLease, spawn_leased_blocking},
    scan,
    workspace_budget::Reservation,
};
use axum::{
    body::Body,
    http::{Response, StatusCode, header},
};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use diffy::Patch;
use futures_util::StreamExt as _;
use regex::{Regex, RegexBuilder};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    io::{self, Read as _, Write as _},
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::io::AsyncReadExt as _;
use tracing::warn;

pub(crate) const READ_BYTES_DEFAULT_MAX_BYTES: u64 = 50 * 1024 * 1024;
pub(crate) const READ_BYTES_HARD_MAX_BYTES: u64 = 50 * 1024 * 1024;
pub(crate) const READ_BYTES_STREAM_CHUNK_SIZE: usize = 64 * 1024;
pub(crate) const WRITE_BYTES_DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const WRITE_BYTES_HARD_MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_EDIT_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_GREP_DEPTH: usize = 128;
const GREP_REGEX_SIZE_LIMIT: usize = 1 << 20;

pub(crate) enum VirtualTarget {
    Workspace(Vec<OsString>),
    Skills(Vec<OsString>),
}

pub(crate) fn namespace_workspace(state: &AppState, namespace_key: &str) -> PathBuf {
    state.workspace_root.join(namespace_key)
}

pub(crate) fn workspace_host_path(
    state: &AppState,
    namespace_key: &str,
    components: &[OsString],
) -> PathBuf {
    let mut path = state.workspace_root.join(namespace_key);
    for component in components {
        path.push(component);
    }
    path
}

pub(crate) fn workspace_relative_path(components: &[OsString]) -> PathBuf {
    let mut path = PathBuf::new();
    for component in components {
        path.push(component);
    }
    path
}

pub(crate) fn join_virtual_path(prefix: &str, rel: &Path) -> String {
    let rel = rel.to_string_lossy().replace('\\', "/");
    if rel.is_empty() {
        prefix.to_string()
    } else {
        format!("{prefix}/{rel}")
    }
}

pub(crate) fn is_dotenv_component(name: &OsStr) -> bool {
    name == OsStr::new(".env")
}

pub(crate) fn reject_skills_dotenv(components: &[OsString]) -> Result<(), RuntimeError> {
    if components.iter().any(|c| is_dotenv_component(c)) {
        return Err(RuntimeError::new(
            ErrorCode::PathNotAllowed,
            "access to skill .env files is forbidden",
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn is_symlink_loop(error: &io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
}

#[cfg(not(unix))]
pub(crate) fn is_symlink_loop(_error: &io::Error) -> bool {
    false
}

#[cfg(unix)]
fn is_socket_open_error(error: &io::Error) -> bool {
    error.raw_os_error() == Some(rustix::io::Errno::NXIO.raw_os_error())
}

#[cfg(not(unix))]
fn is_socket_open_error(_error: &io::Error) -> bool {
    false
}

pub(crate) fn open_or_create_dir_nofollow(
    parent: &Dir,
    name: &Path,
    create_if_missing: bool,
) -> io::Result<Dir> {
    match parent.open_dir_nofollow(name) {
        Ok(directory) => Ok(directory),
        Err(error) if create_if_missing && error.kind() == io::ErrorKind::NotFound => {
            if let Err(error) = parent.create_dir(name)
                && error.kind() != io::ErrorKind::AlreadyExists
            {
                return Err(error);
            }
            parent.open_dir_nofollow(name)
        }
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
pub(crate) fn sync_cap_directory(directory: &Dir) -> io::Result<()> {
    directory
        .open(".")
        .and_then(|directory| directory.into_std().sync_all())
}

#[cfg(not(unix))]
pub(crate) fn sync_cap_directory(_directory: &Dir) -> io::Result<()> {
    Ok(())
}

pub(crate) fn adjacent_temporary_name_io(destination: &OsStr) -> io::Result<OsString> {
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)
        .map_err(|_| io::Error::other("create workspace temporary name failed"))?;
    let suffix = crate::hex_string(&nonce);
    Ok(OsString::from(format!(
        ".{}.agent-runtime-{suffix}.tmp",
        destination.to_string_lossy()
    )))
}

fn adjacent_temporary_name(destination: &OsStr) -> Result<OsString, RuntimeError> {
    adjacent_temporary_name_io(destination).map_err(|_| {
        RuntimeError::new(
            ErrorCode::Internal,
            "create workspace temporary name failed",
        )
    })
}

pub(crate) fn open_regular_file_nofollow(parent: &Dir, name: &OsStr) -> io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_fs_ext::OpenOptionsExt as _;

        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = parent.open_with(Path::new(name), &options)?.into_std();
    let metadata = file.metadata()?;
    if metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "path is a directory",
        ));
    }
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    Ok(file)
}

pub(crate) fn resolve_virtual_target(
    state: &AppState,
    common: &CommonRequest,
    raw: &str,
) -> Result<VirtualTarget, RuntimeError> {
    let raw = if raw.trim().is_empty() {
        "/workspace"
    } else {
        raw.trim()
    };
    let (is_skills, rel) = split_virtual_target(state, &common.cwd, raw)?;
    let components = path_components(&rel)?;
    if is_skills {
        Ok(VirtualTarget::Skills(components))
    } else {
        Ok(VirtualTarget::Workspace(components))
    }
}

fn split_virtual_target(
    state: &AppState,
    cwd: &str,
    raw: &str,
) -> Result<(bool, PathBuf), RuntimeError> {
    let raw = raw.replace('\\', "/");
    if raw == "/workspace" {
        return Ok((false, PathBuf::new()));
    }
    if let Some(rest) = raw.strip_prefix("/workspace/") {
        return Ok((false, PathBuf::from(rest)));
    }
    if raw == "/skills" {
        if state.skills_root.is_none() {
            return Err(RuntimeError::new(
                ErrorCode::PathNotFound,
                "skills root is disabled",
            ));
        }
        return Ok((true, PathBuf::new()));
    }
    if let Some(rest) = raw.strip_prefix("/skills/") {
        if state.skills_root.is_none() {
            return Err(RuntimeError::new(
                ErrorCode::PathNotFound,
                "skills root is disabled",
            ));
        }
        return Ok((true, PathBuf::from(rest)));
    }
    if raw.starts_with('/') {
        return Err(RuntimeError::new(
            ErrorCode::PathNotAllowed,
            "absolute paths must be under /workspace or /skills",
        ));
    }
    let cwd = if cwd.trim().is_empty() {
        "/workspace"
    } else {
        cwd.trim()
    };
    let (cwd_is_skills, cwd_rel) = split_virtual_target(state, "/workspace", cwd)?;
    Ok((cwd_is_skills, cwd_rel.join(raw)))
}

fn path_components(relative: &Path) -> Result<Vec<OsString>, RuntimeError> {
    if relative.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "path contains a NUL byte",
        ));
    }
    let mut components = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => components.push(name.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RuntimeError::new(
                    ErrorCode::PathNotAllowed,
                    "path traversal is not allowed",
                ));
            }
        }
    }
    Ok(components)
}

fn workspace_write_components(
    state: &AppState,
    common: &CommonRequest,
    raw: &str,
) -> Result<Vec<OsString>, RuntimeError> {
    let VirtualTarget::Workspace(components) = resolve_virtual_target(state, common, raw)? else {
        return Err(RuntimeError::new(
            ErrorCode::PathNotAllowed,
            "skills are read-only",
        ));
    };
    if components.is_empty() {
        return Err(RuntimeError::new(
            ErrorCode::WrongFileType,
            "write target must name a file",
        ));
    }
    Ok(components)
}

/// Turns a file system error into the code that tells the caller what to do about it.
fn io_error(context: &str, error: io::Error) -> RuntimeError {
    use io::ErrorKind;

    let code = match error.kind() {
        ErrorKind::NotFound => {
            return RuntimeError::new(
                ErrorCode::PathNotFound,
                format!("{context}: path not found"),
            );
        }
        _ if is_symlink_loop(&error) => {
            return RuntimeError::new(
                ErrorCode::PathNotAllowed,
                format!("{context}: path is a symbolic link"),
            );
        }
        ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
        // `open_regular_file_nofollow` reports special files as invalid input.
        ErrorKind::NotADirectory | ErrorKind::IsADirectory | ErrorKind::InvalidInput => {
            ErrorCode::WrongFileType
        }
        _ if is_socket_open_error(&error) => ErrorCode::WrongFileType,
        ErrorKind::InvalidFilename => ErrorCode::NameTooLong,
        ErrorKind::InvalidData => ErrorCode::NotUtf8,
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => ErrorCode::DiskFull,
        _ => return RuntimeError::internal(context, error),
    };
    RuntimeError::new(code, format!("{context}: {error}"))
}

/// Opening a symbolic link and opening a regular file as a directory fail with the same system
/// error, so the entry is inspected again to tell them apart.
fn directory_error(parent: &Dir, name: &Path, error: io::Error) -> RuntimeError {
    if parent
        .symlink_metadata(name)
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        return RuntimeError::new(
            ErrorCode::PathNotAllowed,
            "resolved path escapes namespace: a directory in the path is a symbolic link",
        );
    }
    io_error("open directory failed", error)
}

pub(crate) fn open_workspace_namespace_nofollow(
    workspace_root: &Path,
    namespace: &str,
    create_namespace: bool,
) -> Result<Dir, RuntimeError> {
    let root = Dir::open_ambient_dir(workspace_root, ambient_authority())
        .map_err(|error| RuntimeError::internal("open workspace root failed", error))?;
    let namespace = Path::new(namespace);
    open_or_create_dir_nofollow(&root, namespace, create_namespace)
        .map_err(|error| directory_error(&root, namespace, error))
}

pub(crate) fn open_workspace_dir_nofollow(
    workspace_root: &Path,
    namespace: &str,
    components: &[OsString],
    create_parents: bool,
) -> Result<Dir, RuntimeError> {
    let mut directory =
        open_workspace_namespace_nofollow(workspace_root, namespace, create_parents)?;
    for component in components {
        let component = Path::new(component);
        directory = open_or_create_dir_nofollow(&directory, component, create_parents)
            .map_err(|error| directory_error(&directory, component, error))?;
    }
    Ok(directory)
}

fn open_workspace_file_parent_nofollow(
    workspace_root: &Path,
    namespace: &str,
    components: &[OsString],
    create_parents: bool,
) -> Result<(Dir, OsString), RuntimeError> {
    let (file_name, parent_components) = components
        .split_last()
        .ok_or_else(|| RuntimeError::new(ErrorCode::WrongFileType, "target must name a file"))?;
    let directory =
        open_workspace_dir_nofollow(workspace_root, namespace, parent_components, create_parents)?;
    Ok((directory, file_name.clone()))
}

fn skills_root_error(error: io::Error) -> RuntimeError {
    if error.kind() == io::ErrorKind::NotFound {
        RuntimeError::new(ErrorCode::PathNotFound, "skills root not found")
    } else {
        RuntimeError::new(ErrorCode::SkillsInvalid, "open skills root failed").with_source(error)
    }
}

pub(crate) fn open_skills_root_nofollow(skills_root: &Path) -> Result<Dir, RuntimeError> {
    let Some(name) = skills_root.file_name() else {
        return Dir::open_ambient_dir(skills_root, ambient_authority()).map_err(skills_root_error);
    };
    let parent = skills_root
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent_dir =
        Dir::open_ambient_dir(parent, ambient_authority()).map_err(skills_root_error)?;
    parent_dir
        .open_dir_nofollow(Path::new(name))
        .map_err(skills_root_error)
}

pub(crate) fn open_skills_dir_nofollow(
    skills_root: &Path,
    components: &[OsString],
) -> Result<Dir, RuntimeError> {
    reject_skills_dotenv(components)?;
    let mut directory = open_skills_root_nofollow(skills_root)?;
    for component in components {
        let component = Path::new(component);
        directory = directory
            .open_dir_nofollow(component)
            .map_err(|error| directory_error(&directory, component, error))?;
    }
    Ok(directory)
}

fn open_skills_file_parent_nofollow(
    skills_root: &Path,
    components: &[OsString],
) -> Result<(Dir, OsString), RuntimeError> {
    reject_skills_dotenv(components)?;
    let (file_name, parent_components) = components.split_last().ok_or_else(|| {
        RuntimeError::new(ErrorCode::WrongFileType, "read failed: path is a directory")
    })?;
    let directory = open_skills_dir_nofollow(skills_root, parent_components)?;
    Ok((directory, file_name.clone()))
}

pub(crate) struct LeasedByteStream {
    inner: tokio_util::io::ReaderStream<tokio::io::Take<tokio::fs::File>>,
    _use_lease: NamespaceLease,
}

impl futures_util::Stream for LeasedByteStream {
    type Item = io::Result<bytes::Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Err(error))) => {
                warn!(error = %error, "read_bytes stream failed");
                Poll::Ready(Some(Err(error)))
            }
            other => other,
        }
    }
}

pub(crate) async fn open_workspace_file_stream(
    state: &AppState,
    req: &ReadBytesRequest,
    identity: &RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<Response<Body>, RuntimeError> {
    let max_bytes = match req.max_bytes {
        Some(0) => {
            return Err(RuntimeError::new(
                ErrorCode::InvalidArgument,
                "max_bytes must be positive",
            ));
        }
        Some(limit) => limit.min(READ_BYTES_HARD_MAX_BYTES),
        None => READ_BYTES_DEFAULT_MAX_BYTES,
    };
    let VirtualTarget::Workspace(components) =
        resolve_virtual_target(state, &req.common, &req.path)?
    else {
        return Err(RuntimeError::new(
            ErrorCode::PathNotAllowed,
            "read_bytes is only allowed under /workspace",
        ));
    };
    if components.is_empty() {
        return Err(RuntimeError::new(
            ErrorCode::WrongFileType,
            "read_bytes failed: path is a directory",
        ));
    }

    let workspace_root = state.workspace_root.clone();
    let namespace_key = identity.namespace_key().to_string();
    let (std_file, file_len) = spawn_leased_blocking(
        Arc::clone(&use_lease),
        move |_| -> Result<(std::fs::File, u64), RuntimeError> {
            let (parent, file_name) = open_workspace_file_parent_nofollow(
                &workspace_root,
                &namespace_key,
                &components,
                false,
            )?;
            let std_file = open_regular_file_nofollow(&parent, &file_name)
                .map_err(|error| io_error("read_bytes failed", error))?;
            let file_len = std_file
                .metadata()
                .map_err(|error| io_error("read_bytes failed", error))?
                .len();
            if file_len == 0 {
                return Err(RuntimeError::new(
                    ErrorCode::InvalidArgument,
                    "read_bytes failed: file is empty",
                ));
            }
            if file_len > max_bytes {
                return Err(RuntimeError::new(
                    ErrorCode::FileTooLarge,
                    format!(
                        "read_bytes failed: file size {file_len} exceeds max_bytes {max_bytes}"
                    ),
                ));
            }
            Ok((std_file, file_len))
        },
    )
    .await
    .map_err(|error| RuntimeError::internal("workspace read_bytes task failed", error))??;

    let tokio_file = tokio::fs::File::from_std(std_file);
    let limited = tokio_file.take(file_len);
    let stream = LeasedByteStream {
        inner: tokio_util::io::ReaderStream::with_capacity(limited, READ_BYTES_STREAM_CHUNK_SIZE),
        _use_lease: use_lease,
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, file_len.to_string())
        .body(Body::from_stream(stream))
        .map_err(|error| RuntimeError::internal("build read_bytes response failed", error))
}

pub(crate) async fn read_file(
    state: &AppState,
    req: &ReadRequest,
    identity: &RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<TextResponse, RuntimeError> {
    let max_output_chars = state.max_output_chars;
    let data = match resolve_virtual_target(state, &req.common, &req.path)? {
        VirtualTarget::Workspace(components) => {
            if components.is_empty() {
                return Err(RuntimeError::new(
                    ErrorCode::WrongFileType,
                    "read failed: path is a directory",
                ));
            }
            let workspace_root = state.workspace_root.clone();
            let namespace_key = identity.namespace_key().to_string();
            spawn_leased_blocking(use_lease, move |cancel| {
                let (parent, file_name) = open_workspace_file_parent_nofollow(
                    &workspace_root,
                    &namespace_key,
                    &components,
                    false,
                )?;
                let mut file = open_regular_file_nofollow(&parent, &file_name)
                    .map_err(|error| io_error("read failed", error))?;
                scan::read_text_bounded_cancellable(&mut file, max_output_chars, &cancel)
                    .map_err(|error| io_error("read failed", error))
            })
            .await
            .map_err(|error| RuntimeError::internal("workspace read task failed", error))??
        }
        VirtualTarget::Skills(components) => {
            reject_skills_dotenv(&components)?;
            if components.is_empty() {
                return Err(RuntimeError::new(
                    ErrorCode::WrongFileType,
                    "read failed: path is a directory",
                ));
            }
            let skills_root = state.skills_root.clone().ok_or_else(|| {
                RuntimeError::new(ErrorCode::PathNotFound, "skills root is disabled")
            })?;
            spawn_leased_blocking(use_lease, move |cancel| {
                let (parent, file_name) =
                    open_skills_file_parent_nofollow(&skills_root, &components)?;
                let mut file = open_regular_file_nofollow(&parent, &file_name)
                    .map_err(|error| io_error("read failed", error))?;
                scan::read_text_bounded_cancellable(&mut file, max_output_chars, &cancel)
                    .map_err(|error| io_error("read failed", error))
            })
            .await
            .map_err(|error| RuntimeError::internal("skills read task failed", error))??
        }
    };
    Ok(TextResponse {
        content: data.text,
        ok: true,
        truncated: data.truncated,
        ..Default::default()
    })
}

pub(crate) async fn grep_files(
    state: &AppState,
    req: &GrepRequest,
    identity: &RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<TextResponse, RuntimeError> {
    if req.pattern.trim().is_empty() {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "pattern is empty",
        ));
    }
    let target = if req.path.trim().is_empty() {
        req.common.cwd.as_str()
    } else {
        req.path.as_str()
    };
    let virtual_target = resolve_virtual_target(state, &req.common, target)?;
    if let VirtualTarget::Skills(components) = &virtual_target {
        reject_skills_dotenv(components)?;
    }

    let pattern = req.pattern.clone();
    let re = tokio::task::spawn_blocking(move || compile_grep_regex(&pattern))
        .await
        .map_err(|error| RuntimeError::internal("grep regex task failed", error))??;

    let max_output_chars = state.max_output_chars;
    let output = match virtual_target {
        VirtualTarget::Workspace(components) => {
            let workspace_root = state.workspace_root.clone();
            let namespace_key = identity.namespace_key().to_string();
            spawn_leased_blocking(use_lease, move |cancel| {
                grep_target_nofollow_sync(
                    || open_workspace_namespace_nofollow(&workspace_root, &namespace_key, false),
                    |comps| {
                        open_workspace_file_parent_nofollow(
                            &workspace_root,
                            &namespace_key,
                            comps,
                            false,
                        )
                    },
                    &components,
                    "/workspace",
                    false,
                    &re,
                    max_output_chars,
                    cancel,
                )
            })
            .await
            .map_err(|error| RuntimeError::internal("workspace grep task failed", error))??
        }
        VirtualTarget::Skills(components) => {
            let skills_root = state.skills_root.clone().ok_or_else(|| {
                RuntimeError::new(ErrorCode::PathNotFound, "skills root is disabled")
            })?;
            spawn_leased_blocking(use_lease, move |cancel| {
                grep_target_nofollow_sync(
                    || open_skills_root_nofollow(&skills_root),
                    |comps| open_skills_file_parent_nofollow(&skills_root, comps),
                    &components,
                    "/skills",
                    true,
                    &re,
                    max_output_chars,
                    cancel,
                )
            })
            .await
            .map_err(|error| RuntimeError::internal("skills grep task failed", error))??
        }
    };
    Ok(TextResponse {
        output: output.text,
        ok: true,
        truncated: output.truncated,
        ..Default::default()
    })
}

fn compile_grep_regex(pattern: &str) -> Result<Regex, RuntimeError> {
    let build = |expr: &str| {
        RegexBuilder::new(expr)
            .size_limit(GREP_REGEX_SIZE_LIMIT)
            .dfa_size_limit(GREP_REGEX_SIZE_LIMIT)
            .build()
    };
    match build(pattern) {
        Ok(re) => Ok(re),
        Err(regex::Error::Syntax(_)) => build(&regex::escape(pattern)).map_err(|e| {
            RuntimeError::new(ErrorCode::InvalidPattern, format!("invalid pattern: {e}"))
        }),
        Err(error) => Err(RuntimeError::new(
            ErrorCode::InvalidPattern,
            format!("invalid pattern: {error}"),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn grep_target_nofollow_sync(
    open_root: impl FnOnce() -> Result<Dir, RuntimeError>,
    open_parent: impl FnOnce(&[OsString]) -> Result<(Dir, OsString), RuntimeError>,
    components: &[OsString],
    virtual_prefix: &str,
    skip_dotenv: bool,
    re: &Regex,
    max_output_chars: usize,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) -> Result<scan::BoundedText, RuntimeError> {
    let mut output = String::new();
    let mut budget = scan::ScanBudget::new(scan::ScanLimits::grep(), cancel);
    let mut truncated = !budget.check();
    let relative = workspace_relative_path(components);
    if components.is_empty() && !truncated {
        let directory = open_root()?;
        truncated = grep_directory_nofollow(
            directory,
            relative,
            virtual_prefix,
            skip_dotenv,
            re,
            &mut output,
            max_output_chars,
            &mut budget,
        )?;
        return Ok(scan::finish_bounded_text(
            output,
            truncated || budget.stopped(),
        ));
    }
    if truncated || !budget.enter_entry() {
        return Ok(scan::finish_bounded_text(output, true));
    }

    let (parent, file_name) = open_parent(components)?;
    let metadata = parent
        .symlink_metadata(Path::new(&file_name))
        .map_err(|error| io_error("grep target cannot be opened safely", error))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(RuntimeError::new(
            ErrorCode::PathNotAllowed,
            "grep target is a symbolic link",
        ));
    }
    if file_type.is_dir() {
        let directory = parent
            .open_dir_nofollow(Path::new(&file_name))
            .map_err(|error| directory_error(&parent, Path::new(&file_name), error))?;
        truncated = grep_directory_nofollow(
            directory,
            relative,
            virtual_prefix,
            skip_dotenv,
            re,
            &mut output,
            max_output_chars,
            &mut budget,
        )?;
    } else if file_type.is_file() {
        let mut file = open_regular_file_nofollow(&parent, &file_name)
            .map_err(|error| io_error("grep target cannot be opened safely", error))?;
        truncated = scan::grep_reader_bounded(
            &mut file,
            &join_virtual_path(virtual_prefix, &relative),
            re,
            &mut budget,
            &mut output,
            max_output_chars,
        )
        .map_err(|error| io_error("grep target cannot be read safely", error))?;
    } else {
        return Err(RuntimeError::new(
            ErrorCode::WrongFileType,
            "grep target is not a regular file or directory",
        ));
    }
    Ok(scan::finish_bounded_text(
        output,
        truncated || budget.stopped(),
    ))
}

struct GrepDirFrame {
    dir: Dir,
    relative: PathBuf,
    depth: usize,
    pending_subdirs: Vec<OsString>,
}

#[allow(clippy::too_many_arguments)]
fn grep_directory_nofollow(
    root_dir: Dir,
    root_relative: PathBuf,
    virtual_prefix: &str,
    skip_dotenv: bool,
    re: &Regex,
    output: &mut String,
    max_output_chars: usize,
    budget: &mut scan::ScanBudget,
) -> Result<bool, RuntimeError> {
    let mut stack: Vec<GrepDirFrame> = Vec::new();
    let mut next_dir = Some((root_dir, root_relative, 0_usize));
    let mut hit_depth_cap = false;

    while let Some((directory, relative, depth)) = next_dir.take().or_else(|| {
        while let Some(frame) = stack.last_mut() {
            let Some(subdir_name) = frame.pending_subdirs.pop() else {
                stack.pop();
                continue;
            };
            let child_relative = frame.relative.join(&subdir_name);
            let child_depth = frame.depth + 1;
            let opened = frame.dir.open_dir_nofollow(Path::new(&subdir_name));
            if frame.pending_subdirs.is_empty() {
                stack.pop();
            }
            if let Ok(child) = opened {
                return Some((child, child_relative, child_depth));
            }
        }
        None
    }) {
        if !budget.check() {
            return Ok(true);
        }
        let mut child_dirs = Vec::new();
        {
            let entries = directory
                .entries()
                .map_err(|error| RuntimeError::internal("grep directory failed", error))?;
            for entry in entries {
                if !budget.enter_entry() {
                    return Ok(true);
                }
                let Ok(entry) = entry else {
                    continue;
                };
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_symlink() {
                    continue;
                }
                let name = entry.file_name();
                if skip_dotenv && is_dotenv_component(&name) {
                    continue;
                }
                if file_type.is_dir() {
                    if depth < MAX_GREP_DEPTH {
                        child_dirs.push(name);
                    } else {
                        hit_depth_cap = true;
                    }
                } else if file_type.is_file() {
                    let Ok(mut file) = open_regular_file_nofollow(&directory, &name) else {
                        continue;
                    };
                    let child_relative = relative.join(&name);
                    let stopped = scan::grep_reader_bounded(
                        &mut file,
                        &join_virtual_path(virtual_prefix, &child_relative),
                        re,
                        budget,
                        output,
                        max_output_chars,
                    )
                    .map_err(|error| RuntimeError::internal("grep file failed", error))?;
                    if stopped {
                        return Ok(true);
                    }
                }
            }
        }
        if !child_dirs.is_empty() {
            child_dirs.reverse();
            stack.push(GrepDirFrame {
                dir: directory,
                relative,
                depth,
                pending_subdirs: child_dirs,
            });
        }
    }

    Ok(hit_depth_cap)
}

pub(crate) async fn write_file(
    state: &AppState,
    req: WriteRequest,
    identity: &RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<TextResponse, RuntimeError> {
    let components = workspace_write_components(state, &req.common, &req.path)?;
    let content = req.content.into_bytes();
    let bytes = content.len();
    write_workspace_file_nofollow(
        state,
        identity.namespace_key(),
        components,
        content,
        "write failed",
        true,
        use_lease,
    )
    .await?;
    Ok(TextResponse {
        ok: true,
        bytes,
        ..Default::default()
    })
}

pub(crate) async fn edit_file(
    state: &AppState,
    req: EditRequest,
    identity: &RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<TextResponse, RuntimeError> {
    let components = workspace_write_components(state, &req.common, &req.path)?;
    let workspace_root = state.workspace_root.clone();
    let namespace_key = identity.namespace_key().to_string();
    let read_components = components.clone();
    let patch_text = req.patch;
    let read_lease = Arc::clone(&use_lease);
    let edited_bytes =
        spawn_leased_blocking(read_lease, move |_| -> Result<Vec<u8>, RuntimeError> {
            let (parent, file_name) = open_workspace_file_parent_nofollow(
                &workspace_root,
                &namespace_key,
                &read_components,
                false,
            )?;
            let file = open_regular_file_nofollow(&parent, &file_name)
                .map_err(|error| io_error("read before edit failed", error))?;
            let file_len = file
                .metadata()
                .map_err(|error| {
                    io_error("read before edit failed", error)
                })?
                .len();
            if file_len > MAX_EDIT_FILE_BYTES {
                return Err(RuntimeError::new(ErrorCode::FileTooLarge, format!(
                    "edit failed: file size {file_len} exceeds max edit size {MAX_EDIT_FILE_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity((file_len as usize).min(64 * 1024));
            file.take(MAX_EDIT_FILE_BYTES + 1)
                .read_to_end(&mut raw)
                .map_err(|error| {
                    io_error("read before edit failed", error)
                })?;
            if raw.len() as u64 > MAX_EDIT_FILE_BYTES {
                return Err(RuntimeError::new(ErrorCode::FileTooLarge, format!(
                    "edit failed: file exceeds max edit size {MAX_EDIT_FILE_BYTES}"
                )));
            }
            let original = String::from_utf8(raw).map_err(|_| {
                RuntimeError::new(ErrorCode::NotUtf8, "read before edit failed: file is not valid UTF-8")
            })?;
            let patch = Patch::from_str(&patch_text)
                .map_err(|e| RuntimeError::new(ErrorCode::InvalidPatch, format!("invalid unified diff: {e}")))?;
            let edited = diffy::apply(&original, &patch)
                .map_err(|e| RuntimeError::new(ErrorCode::PatchConflict, format!("apply patch failed: {e}")))?;
            Ok(edited.into_bytes())
        })
        .await
        .map_err(|error| RuntimeError::internal("workspace edit task failed", error))??;

    let bytes = edited_bytes.len();
    write_workspace_file_nofollow(
        state,
        identity.namespace_key(),
        components,
        edited_bytes,
        "write edited file failed",
        false,
        use_lease,
    )
    .await?;
    Ok(TextResponse {
        ok: true,
        bytes,
        ..Default::default()
    })
}

struct WriteBytesState {
    parent: Dir,
    file_name: OsString,
    temporary: OsString,
    file: Option<cap_std::fs::File>,
    reservation: Option<Reservation>,
    committed: bool,
    _use_lease: NamespaceLease,
}

impl Drop for WriteBytesState {
    fn drop(&mut self) {
        if !self.committed {
            self.file.take();
            let _ = self.parent.remove_file(Path::new(&self.temporary));
        }
    }
}

struct AsyncWriteBytesGuard {
    state: Option<WriteBytesState>,
}

impl AsyncWriteBytesGuard {
    async fn abort(mut self) {
        if let Some(state) = self.state.take() {
            let _ = tokio::task::spawn_blocking(move || drop(state)).await;
        }
    }
}

impl Drop for AsyncWriteBytesGuard {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || drop(state));
            } else {
                drop(state);
            }
        }
    }
}

pub(crate) async fn write_workspace_bytes_stream(
    state: &AppState,
    common: &CommonRequest,
    raw_path: &str,
    max_bytes: u64,
    identity: &RuntimeIdentity,
    use_lease: NamespaceLease,
    body: Body,
) -> Result<WriteBytesResponse, RuntimeError> {
    let VirtualTarget::Workspace(components) = resolve_virtual_target(state, common, raw_path)?
    else {
        return Err(RuntimeError::new(
            ErrorCode::PathNotAllowed,
            "write_bytes is only allowed under /workspace",
        ));
    };
    if components.is_empty() {
        return Err(RuntimeError::new(
            ErrorCode::WrongFileType,
            "write_bytes failed: path is a directory",
        ));
    }
    let virtual_path = join_virtual_path("/workspace", &workspace_relative_path(&components));
    let target = workspace_host_path(state, identity.namespace_key(), &components);
    let workspace_root = state.workspace_root.clone();
    let namespace_key = identity.namespace_key().to_string();
    let budget = state.workspace_budget.clone();
    let setup_lease = Arc::clone(&use_lease);

    let opened = tokio::task::spawn_blocking(move || -> Result<WriteBytesState, RuntimeError> {
        let (parent, file_name) = open_workspace_file_parent_nofollow(
            &workspace_root,
            &namespace_key,
            &components,
            true,
        )?;
        check_safe_write_destination(&parent, &file_name, "write_bytes failed")?;
        let reservation = budget.begin_replace(&target)?;
        let temporary = adjacent_temporary_name(&file_name)?;
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        let file = parent
            .open_with(Path::new(&temporary), &options)
            .map_err(|error| io_error("write_bytes failed", error))?;
        Ok(WriteBytesState {
            parent,
            file_name,
            temporary,
            file: Some(file),
            reservation: Some(reservation),
            committed: false,
            _use_lease: setup_lease,
        })
    })
    .await
    .map_err(|error| RuntimeError::internal("workspace write_bytes setup failed", error))??;

    let mut guard = AsyncWriteBytesGuard {
        state: Some(opened),
    };
    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut bytes_written = 0_u64;

    while let Some(chunk_result) = stream.next().await {
        let chunk = match chunk_result {
            Ok(chunk) => chunk,
            Err(error) => {
                guard.abort().await;
                return Err(RuntimeError::new(
                    ErrorCode::BodyIncomplete,
                    format!("write_bytes failed: read request body: {error}"),
                ));
            }
        };
        if chunk.is_empty() {
            continue;
        }
        let next_total = match bytes_written.checked_add(chunk.len() as u64) {
            Some(total) if total <= max_bytes => total,
            _ => {
                guard.abort().await;
                return Err(RuntimeError::new(
                    ErrorCode::BodyTooLarge,
                    format!("write_bytes failed: body exceeds max_bytes {max_bytes}"),
                ));
            }
        };
        hasher.update(&chunk);
        let mut write_state = guard.state.take().ok_or_else(|| {
            RuntimeError::new(ErrorCode::Internal, "write_bytes state unavailable")
        })?;
        let (write_state, write_res) = tokio::task::spawn_blocking(move || {
            let result = (|| {
                write_state
                    .reservation
                    .as_mut()
                    .ok_or_else(|| {
                        RuntimeError::new(
                            ErrorCode::Internal,
                            "write_bytes reservation unavailable",
                        )
                    })?
                    .reserve_total(next_total)
                    .map_err(RuntimeError::from)?;
                write_state
                    .file
                    .as_mut()
                    .ok_or_else(|| {
                        RuntimeError::new(ErrorCode::Internal, "write_bytes temp file unavailable")
                    })?
                    .write_all(&chunk)
                    .map_err(|error| io_error("write_bytes failed", error))?;
                Ok(())
            })();
            (write_state, result)
        })
        .await
        .map_err(|error| {
            RuntimeError::internal("workspace write_bytes write task failed", error)
        })?;
        guard.state = Some(write_state);
        if let Err(error) = write_res {
            guard.abort().await;
            return Err(error);
        }
        bytes_written = next_total;
    }

    let mut commit_state = guard
        .state
        .take()
        .ok_or_else(|| RuntimeError::new(ErrorCode::Internal, "write_bytes state unavailable"))?;
    tokio::task::spawn_blocking(move || -> Result<(), RuntimeError> {
        if bytes_written == 0 {
            commit_state
                .reservation
                .as_mut()
                .ok_or_else(|| {
                    RuntimeError::new(ErrorCode::Internal, "write_bytes reservation unavailable")
                })?
                .reserve_total(0)
                .map_err(RuntimeError::from)?;
        }
        let file = commit_state.file.take().ok_or_else(|| {
            RuntimeError::new(ErrorCode::Internal, "write_bytes temp file unavailable")
        })?;
        file.sync_all()
            .map_err(|error| io_error("write_bytes failed", error))?;
        drop(file);
        check_safe_write_destination(
            &commit_state.parent,
            &commit_state.file_name,
            "write_bytes failed",
        )?;
        commit_state
            .parent
            .rename(
                Path::new(&commit_state.temporary),
                &commit_state.parent,
                Path::new(&commit_state.file_name),
            )
            .map_err(|error| io_error("write_bytes failed", error))?;
        commit_state.committed = true;
        if let Some(reservation) = commit_state.reservation.take() {
            reservation.commit();
        }
        sync_cap_directory(&commit_state.parent).map_err(|error| {
            RuntimeError::internal("write_bytes failed: sync directory failed", error)
        })?;
        Ok(())
    })
    .await
    .map_err(|error| RuntimeError::internal("workspace write_bytes commit task failed", error))??;

    Ok(WriteBytesResponse {
        ok: true,
        path: virtual_path,
        bytes_written,
        sha256: crate::hex_string(&hasher.finalize()),
    })
}

fn check_safe_write_destination(
    parent: &Dir,
    file_name: &OsStr,
    error_prefix: &'static str,
) -> Result<(), RuntimeError> {
    match parent.symlink_metadata(Path::new(file_name)) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(RuntimeError::new(
            ErrorCode::PathNotAllowed,
            format!("{error_prefix}: destination is a symbolic link"),
        )),
        Ok(metadata) if !metadata.is_file() => Err(RuntimeError::new(
            ErrorCode::WrongFileType,
            format!("{error_prefix}: destination is not a regular file"),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error_prefix, error)),
    }
}

#[allow(clippy::too_many_arguments)]
async fn write_workspace_file_nofollow(
    state: &AppState,
    namespace_key: &str,
    components: Vec<OsString>,
    content: Vec<u8>,
    error_prefix: &'static str,
    create_parents: bool,
    use_lease: NamespaceLease,
) -> Result<usize, RuntimeError> {
    let workspace_root = state.workspace_root.clone();
    let target = workspace_host_path(state, namespace_key, &components);
    let budget = state.workspace_budget.clone();
    let namespace_key = namespace_key.to_string();
    spawn_leased_blocking(use_lease, move |_| {
        let (parent, file_name) = open_workspace_file_parent_nofollow(
            &workspace_root,
            &namespace_key,
            &components,
            create_parents,
        )?;
        check_safe_write_destination(&parent, &file_name, error_prefix)?;
        let reservation = budget.reserve_replace(target, content.len() as u64)?;
        let temporary = adjacent_temporary_name(&file_name)?;
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        let result = (|| -> Result<(), RuntimeError> {
            let mut file = parent
                .open_with(Path::new(&temporary), &options)
                .map_err(|error| io_error(error_prefix, error))?;
            file.write_all(&content)
                .map_err(|error| io_error(error_prefix, error))?;
            file.sync_all()
                .map_err(|error| io_error(error_prefix, error))?;
            parent
                .rename(Path::new(&temporary), &parent, Path::new(&file_name))
                .map_err(|error| io_error(error_prefix, error))?;
            reservation.commit();
            sync_cap_directory(&parent).map_err(|error| {
                RuntimeError::internal(format!("{error_prefix}: sync directory failed"), error)
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = parent.remove_file(Path::new(&temporary));
        }
        result?;
        Ok(content.len())
    })
    .await
    .map_err(|error| RuntimeError::internal("workspace write task failed", error))?
}

pub(crate) async fn reset_namespace(
    state: &AppState,
    req: &ResetRequest,
    identity: &RuntimeIdentity,
) -> Result<ResetResponse, RuntimeError> {
    // The key is a hash, so the paths below cannot leave the workspace root. If one of them was
    // replaced by a symbolic link, only the link is removed.
    let key = identity.namespace_key();
    debug_assert!(key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let workspace = namespace_workspace(state, key);
    let removed = if tokio::fs::symlink_metadata(&workspace).await.is_ok() {
        remove_dir_all_permissive(workspace)
            .await
            .map_err(|e| RuntimeError::internal("reset workspace failed", e))?;
        true
    } else {
        false
    };
    let jail_root = state.workspace_root.join(".runtime-jails").join(key);
    if tokio::fs::symlink_metadata(&jail_root).await.is_ok() {
        remove_dir_all_permissive(jail_root)
            .await
            .map_err(|e| RuntimeError::internal("reset sandbox failed", e))?;
    }
    Ok(ResetResponse {
        ok: true,
        namespace_hash: crate::hash(&req.common.namespace),
        removed,
    })
}

async fn remove_dir_all_permissive(path: PathBuf) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        make_owner_dirs_removable(&path);
        std::fs::remove_dir_all(&path)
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
