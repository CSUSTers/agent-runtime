use crate::{
    AppState, CommonRequest, GrepRequest, ReadBytesRequest, ReadRequest, RuntimeError,
    TextResponse,
    error::ErrorCode,
    identity::RuntimeIdentity,
    namespace_gate::{NamespaceLease, spawn_leased_blocking},
    remove_tree::remove_tree,
    scan,
    skills::{FrozenSkillSnapshot, hidden_paths},
    workspace_budget::WorkspaceBudget,
};
use axum::{
    body::Body,
    http::{Response, StatusCode, header},
};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, FileType, OpenOptions, ReadDir},
};
use futures_util::TryStreamExt as _;
use regex::bytes::{Regex, RegexBuilder};
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    io::{self, Read as _, Seek as _, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::io::AsyncReadExt as _;
use tokio_util::io::ReaderStream;
use tracing::warn;

mod change;
mod list;
mod trash;
mod write;

pub(crate) use change::{delete_path, move_path};
pub(crate) use list::{list_files, stat_file};
pub(crate) use trash::TRASH_DIRECTORY;
pub use trash::Trash;
pub(crate) use write::{edit_file, write_file, write_workspace_bytes_stream};

pub(crate) const READ_BYTES_DEFAULT_MAX_BYTES: u64 = 50 * 1024 * 1024;
const HEADER_FILE_SIZE: &str = "x-runtime-file-size";
pub(crate) const READ_BYTES_STREAM_CHUNK_SIZE: usize = 64 * 1024;
pub(crate) const WRITE_BYTES_DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const WRITE_BYTES_HARD_MAX_BYTES: u64 = 256 * 1024 * 1024;
const GREP_REGEX_SIZE_LIMIT: usize = 1 << 20;
/// Below the workspace root, next to the namespaces.
pub(crate) const JAILS_DIRECTORY: &str = ".runtime-jails";
const TEMPORARY_NAME_MARKER: &str = ".agent-runtime-";
const TEMPORARY_NAME_SUFFIX: &str = ".tmp";
/// The rest of a file name, which has at most 255 bytes, is needed for the parts that are added.
const TEMPORARY_NAME_MAX_ORIGIN_BYTES: usize = 219;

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
    let mut path = prefix.to_string();
    for component in rel {
        path.push('/');
        path.push_str(&component.to_string_lossy());
    }
    path
}

pub(crate) fn is_dotenv_component(name: &OsStr) -> bool {
    name == OsStr::new(".env")
}

fn reject_skills_dotenv(components: &[OsString]) -> Result<(), RuntimeError> {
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

/// `.<file name>.agent-runtime-<16 hexadecimal digits>.tmp`. `is_temporary_name` has to recognize
/// it, also in files that an older version left behind.
pub(crate) fn adjacent_temporary_name_io(destination: &OsStr) -> io::Result<OsString> {
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)
        .map_err(|_| io::Error::other("create workspace temporary name failed"))?;
    let nonce = crate::hex_string(&nonce);
    let origin = destination.to_string_lossy();
    let origin = &origin[..origin.floor_char_boundary(TEMPORARY_NAME_MAX_ORIGIN_BYTES)];
    Ok(OsString::from(format!(
        ".{origin}{TEMPORARY_NAME_MARKER}{nonce}{TEMPORARY_NAME_SUFFIX}"
    )))
}

pub(crate) fn is_temporary_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix('.')?.strip_suffix(TEMPORARY_NAME_SUFFIX))
        .and_then(|name| name.rsplit_once(TEMPORARY_NAME_MARKER))
        .is_some_and(|(_, nonce)| {
            nonce.len() == 16
                && nonce
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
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
        if let Some(name) = components.first()
            && !is_dotenv_component(name)
            && state.skill_snapshot.hides(name)
        {
            return Err(RuntimeError::new(
                ErrorCode::PathNotAllowed,
                "path does not belong to a usable skill",
            ));
        }
        Ok(VirtualTarget::Skills(components))
    } else {
        Ok(VirtualTarget::Workspace(components))
    }
}

/// Reading removes white space around a path and takes a backslash for a slash. Where another file
/// would be deleted or described then, such paths are rejected.
fn reject_inexact(common: &CommonRequest, field: &str, path: &str) -> Result<(), RuntimeError> {
    let invalid = |message| RuntimeError::new(ErrorCode::InvalidArgument, message);
    if path.is_empty() {
        return Err(invalid(format!("{field} is empty")));
    }
    for (field, path) in [(field, path), ("cwd", &common.cwd)] {
        if path.contains('\\') || path.trim() != path {
            return Err(invalid(format!(
                "{field} must not contain a backslash, and must not begin or end with white space; \
                 if the name itself ends with white space, add a slash"
            )));
        }
    }
    Ok(())
}

pub(crate) fn resolve_exact(
    state: &AppState,
    common: &CommonRequest,
    field: &str,
    path: &str,
) -> Result<VirtualTarget, RuntimeError> {
    reject_inexact(common, field, path)?;
    resolve_virtual_target(state, common, path)
}

fn skills_root(state: &AppState) -> Result<&Path, RuntimeError> {
    state
        .skills_root
        .as_deref()
        .ok_or_else(|| RuntimeError::new(ErrorCode::PathNotFound, "skills root is disabled"))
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
        skills_root(state)?;
        return Ok((true, PathBuf::new()));
    }
    if let Some(rest) = raw.strip_prefix("/skills/") {
        skills_root(state)?;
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
    let name = quoted_name(name.as_os_str());
    match error.kind() {
        io::ErrorKind::NotADirectory => RuntimeError::new(
            ErrorCode::WrongFileType,
            format!("open directory failed: {name} is not a directory"),
        ),
        io::ErrorKind::InvalidFilename => RuntimeError::new(
            ErrorCode::NameTooLong,
            format!("open directory failed: {name} is too long for a file name"),
        ),
        _ => io_error("open directory failed", error),
    }
}

/// One component of a requested path for an error message.
fn quoted_name(name: &OsStr) -> String {
    let name = name.to_string_lossy();
    match name.char_indices().nth(64) {
        Some((end, _)) => format!("\"{}…\"", &name[..end]),
        None => format!("\"{name}\""),
    }
}

fn open_workspace_root(workspace_root: &Path) -> Result<Dir, RuntimeError> {
    Dir::open_ambient_dir(workspace_root, ambient_authority())
        .map_err(|error| RuntimeError::internal("open workspace root failed", error))
}

/// Opens a directory for the runtime itself, below the workspace root and outside of every
/// namespace. Creates it if necessary.
pub(crate) fn open_private_directory(workspace_root: &Path, name: &str) -> io::Result<Dir> {
    let root = Dir::open_ambient_dir(workspace_root, ambient_authority())?;
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = cap_std::fs::DirBuilder::new();
    #[cfg(unix)]
    cap_std::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match root.create_dir_with(name, &builder) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    root.open_dir_nofollow(name)
}

pub(crate) fn open_workspace_namespace_nofollow(
    workspace_root: &Path,
    namespace: &str,
    create_namespace: bool,
) -> Result<Dir, RuntimeError> {
    let root = open_workspace_root(workspace_root)?;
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

pub(crate) fn open_workspace_file_parent_nofollow(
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

async fn hidden_from_commands(
    skills_root: PathBuf,
    skills: FrozenSkillSnapshot,
) -> Result<HashSet<PathBuf>, RuntimeError> {
    let hidden = tokio::task::spawn_blocking(move || hidden_paths(&skills_root, &skills))
        .await
        .map_err(|error| RuntimeError::internal("scan skills task failed", error))?;
    match hidden {
        Ok(hidden) => Ok(hidden
            .into_iter()
            .map(|path| path.relative_path.into())
            .collect()),
        // The skills root does not exist. The caller finds that out when it opens the target.
        Err(error) if error.code == ErrorCode::PathNotFound => Ok(HashSet::new()),
        Err(error) => Err(error),
    }
}

/// Something below /workspace or /skills, with all that is needed to open it on another thread.
struct ReadTarget {
    root: PathBuf,
    /// `None` for /skills.
    namespace_key: Option<String>,
    components: Vec<OsString>,
    skills: FrozenSkillSnapshot,
    /// What commands do not see below /skills.
    hidden: HashSet<PathBuf>,
}

impl ReadTarget {
    async fn resolve(
        state: &AppState,
        common: &CommonRequest,
        identity: &RuntimeIdentity,
        path: &str,
    ) -> Result<Self, RuntimeError> {
        let skills = state.skill_snapshot.clone();
        Ok(match resolve_virtual_target(state, common, path)? {
            VirtualTarget::Workspace(components) => Self {
                root: state.workspace_root.clone(),
                namespace_key: Some(identity.namespace_key().to_string()),
                components,
                skills,
                hidden: HashSet::new(),
            },
            VirtualTarget::Skills(components) => {
                reject_skills_dotenv(&components)?;
                let root = skills_root(state)?.to_path_buf();
                let hidden = hidden_from_commands(root.clone(), skills.clone()).await?;
                let path = workspace_relative_path(&components);
                if path.ancestors().any(|path| hidden.contains(path)) {
                    return Err(RuntimeError::new(
                        ErrorCode::PathNotAllowed,
                        "a link named .env points to this path, so it is hidden",
                    ));
                }
                Self {
                    root,
                    namespace_key: None,
                    components,
                    skills,
                    hidden,
                }
            }
        })
    }

    fn virtual_root(&self) -> &'static str {
        match self.namespace_key {
            Some(_) => "/workspace",
            None => "/skills",
        }
    }

    fn skipped(
        &self,
        budget: &WorkspaceBudget,
        exclude: Vec<String>,
    ) -> Result<Skipped, RuntimeError> {
        if exclude
            .iter()
            .any(|name| name.is_empty() || name.contains('/'))
        {
            return Err(RuntimeError::new(
                ErrorCode::InvalidArgument,
                "exclude must contain names without a slash",
            ));
        }
        Ok(Skipped {
            names: exclude.into_iter().map(Into::into).collect(),
            writes: self
                .namespace_key
                .as_ref()
                .map(|key| (budget.clone(), key.into())),
            skills: self.namespace_key.is_none().then(|| self.skills.clone()),
            hidden: self.hidden.clone(),
        })
    }

    fn relative(&self) -> PathBuf {
        workspace_relative_path(&self.components)
    }

    fn open_dir(&self, components: &[OsString]) -> Result<Dir, RuntimeError> {
        match &self.namespace_key {
            Some(key) => open_workspace_dir_nofollow(&self.root, key, components, false),
            None => open_skills_dir_nofollow(&self.root, components),
        }
    }

    /// The parent directory and the last name, or `None` for /workspace and /skills themselves.
    fn open_parent(&self) -> Result<Option<(Dir, &OsStr)>, RuntimeError> {
        self.components
            .split_last()
            .map(|(name, parents)| Ok((self.open_dir(parents)?, name.as_os_str())))
            .transpose()
    }

    fn open_file(&self, context: &str) -> Result<std::fs::File, RuntimeError> {
        let (parent, name) = self.open_parent()?.ok_or_else(|| {
            RuntimeError::new(
                ErrorCode::WrongFileType,
                format!("{context}: path is a directory"),
            )
        })?;
        open_regular_file_nofollow(&parent, name).map_err(|error| io_error(context, error))
    }
}

pub(crate) async fn open_workspace_file_stream(
    state: &AppState,
    req: &ReadBytesRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<Response<Body>, RuntimeError> {
    if req.max_bytes == Some(0) {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "max_bytes must be positive",
        ));
    }
    let server_max_bytes = state.read_bytes_max_bytes;
    let requested_max_bytes = req.max_bytes.unwrap_or(READ_BYTES_DEFAULT_MAX_BYTES);
    let offset = req.offset.unwrap_or(0);
    let length = req.length.unwrap_or(u64::MAX);
    let target = ReadTarget::resolve(state, &req.common, &identity, &req.path).await?;
    if target.namespace_key.is_none() {
        return Err(RuntimeError::new(
            ErrorCode::PathNotAllowed,
            "read_bytes is only allowed under /workspace",
        ));
    }

    let (std_file, file_len, content_len) = spawn_leased_blocking(
        Arc::clone(&use_lease),
        move |_| -> Result<(std::fs::File, u64, u64), RuntimeError> {
            let mut std_file = target.open_file("read_bytes failed")?;
            let file_len = std_file
                .metadata()
                .map_err(|error| io_error("read_bytes failed", error))?
                .len();
            let offset = offset.min(file_len);
            let content_len = length.min(file_len - offset);
            if content_len > requested_max_bytes.min(server_max_bytes) {
                let limit = if requested_max_bytes > server_max_bytes {
                    format!("the limit of this runtime, {server_max_bytes}")
                } else {
                    format!("max_bytes {requested_max_bytes}")
                };
                let content = if content_len == file_len {
                    "file size"
                } else {
                    "requested length"
                };
                return Err(RuntimeError::new(
                    ErrorCode::FileTooLarge,
                    format!("read_bytes failed: {content} {content_len} exceeds {limit}"),
                ));
            }
            if offset > 0 {
                std_file
                    .seek(SeekFrom::Start(offset))
                    .map_err(|error| io_error("read_bytes failed", error))?;
            }
            Ok((std_file, file_len, content_len))
        },
    )
    .await
    .map_err(|error| RuntimeError::internal("workspace read_bytes task failed", error))??;

    let content = tokio::fs::File::from_std(std_file).take(content_len);
    let stream = ReaderStream::with_capacity(content, READ_BYTES_STREAM_CHUNK_SIZE).inspect_err(
        move |error| {
            // The namespace stays in use until the response has been sent.
            let _lease = &use_lease;
            warn!(%error, "read_bytes stream failed");
        },
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, content_len)
        .header(HEADER_FILE_SIZE, file_len)
        .body(Body::from_stream(stream))
        .map_err(|error| RuntimeError::internal("build read_bytes response failed", error))
}

pub(crate) async fn read_file(
    state: &AppState,
    req: &ReadRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<TextResponse, RuntimeError> {
    let max_output_chars = state.max_output_chars;
    let target = ReadTarget::resolve(state, &req.common, &identity, &req.path).await?;
    let lines = match (req.start_line, req.max_lines) {
        (None, None) => None,
        (Some(0), _) | (_, Some(0)) => {
            return Err(RuntimeError::new(
                ErrorCode::InvalidArgument,
                "start_line and max_lines must not be 0",
            ));
        }
        (start_line, max_lines) => Some((start_line.unwrap_or(1), max_lines.unwrap_or(u64::MAX))),
    };
    spawn_leased_blocking(use_lease, move |cancel| {
        let failed = |error| io_error("read failed", error);
        let mut file = target.open_file("read failed")?;
        let size = Some(file.metadata().map_err(failed)?.len());
        let Some((start_line, max_lines)) = lines else {
            let data = scan::read_text_bounded_cancellable(&mut file, max_output_chars, &cancel)
                .map_err(failed)?;
            return Ok(TextResponse {
                content: data.text,
                ok: true,
                truncated: data.truncated,
                size,
                ..Default::default()
            });
        };
        let mut budget = scan::ScanBudget::new(scan::ScanLimits::lines(), cancel);
        let lines = scan::read_lines(
            &mut file,
            start_line,
            max_lines,
            max_output_chars,
            &mut budget,
        )
        .map_err(|error| match error.kind() {
            io::ErrorKind::TimedOut => RuntimeError::new(
                ErrorCode::FileTooLarge,
                "read failed: counting the lines needs more than 1 GiB or 2 seconds; use \
                 /v1/read_bytes with offset and length",
            ),
            _ => failed(error),
        })?;
        Ok(TextResponse {
            content: lines.text,
            ok: true,
            truncated: lines.next_line.is_some() || lines.line_truncated,
            size,
            start_line: Some(lines.start_line),
            next_line: lines.next_line,
            line_truncated: lines.line_truncated,
            ..Default::default()
        })
    })
    .await
    .map_err(|error| RuntimeError::internal("read task failed", error))?
}

pub(crate) async fn grep_files(
    state: &AppState,
    req: &GrepRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<TextResponse, RuntimeError> {
    if req.pattern.trim().is_empty() {
        return Err(RuntimeError::new(
            ErrorCode::InvalidArgument,
            "pattern is empty",
        ));
    }
    let target = if req.path.trim().is_empty() {
        // The working directory itself.
        "."
    } else {
        req.path.as_str()
    };
    let target = ReadTarget::resolve(state, &req.common, &identity, target).await?;
    let skipped = target.skipped(&state.workspace_budget, req.exclude.clone())?;
    let pattern = req.pattern.clone();
    let re = tokio::task::spawn_blocking(move || compile_grep_regex(&pattern))
        .await
        .map_err(|error| RuntimeError::internal("grep regex task failed", error))??;

    let max_output_chars = state.max_output_chars;
    spawn_leased_blocking(use_lease, move |cancel| {
        grep_target(&target, &skipped, &re, max_output_chars, cancel)
    })
    .await
    .map_err(|error| RuntimeError::internal("grep task failed", error))?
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

fn grep_target(
    target: &ReadTarget,
    skipped: &Skipped,
    re: &Regex,
    max_output_chars: usize,
    cancel: Arc<AtomicBool>,
) -> Result<TextResponse, RuntimeError> {
    let mut output = String::new();
    let mut budget = scan::ScanBudget::new(scan::ScanLimits::grep(), cancel);
    let mut search = |mut file: std::fs::File, relative: &Path, budget: &mut scan::ScanBudget| {
        scan::grep_reader_bounded(
            &mut file,
            &join_virtual_path(target.virtual_root(), relative),
            re,
            budget,
            &mut output,
            max_output_chars,
        )
        .map_err(|error| io_error("grep file failed", error))
    };
    let is_directory = match target.open_parent()? {
        None => true,
        Some((parent, name)) => parent
            .symlink_metadata(name)
            .map_err(|error| io_error("grep target cannot be opened safely", error))?
            .is_dir(),
    };
    if is_directory {
        walk_directory(
            target.open_dir(&target.components)?,
            target.relative(),
            skipped,
            &mut budget,
            |entry, budget| {
                if !entry.file_type.is_file() {
                    return Ok(());
                }
                match open_regular_file_nofollow(entry.parent, entry.name) {
                    Ok(file) => search(file, &entry.relative, budget),
                    Err(error) => {
                        budget.unreadable(&entry.relative, &error);
                        Ok(())
                    }
                }
            },
        )?;
    } else {
        let file = target.open_file("grep target cannot be opened safely")?;
        search(file, &target.relative(), &mut budget)?;
    }
    let output = scan::finish_grep_output(output, &mut budget, max_output_chars);
    Ok(TextResponse {
        output: output.text,
        ok: true,
        truncated: output.truncated,
        truncated_by: budget.limits_hit().iter().copied().collect(),
        ..Default::default()
    })
}

fn hash_file(mut file: std::fs::File, cancel: &AtomicBool) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    while !cancel.load(Ordering::Acquire) {
        match file.read(&mut buffer)? {
            0 => return Ok(crate::hex_string(&hasher.finalize())),
            read => hasher.update(&buffer[..read]),
        }
    }
    Err(io::ErrorKind::Interrupted.into())
}

/// What is left out, with everything below it.
#[derive(Default)]
pub(crate) struct Skipped {
    names: HashSet<OsString>,
    /// Set while a namespace is walked. The temporary files of its running writes are left out.
    writes: Option<(WorkspaceBudget, OsString)>,
    /// Set while /skills is walked.
    skills: Option<FrozenSkillSnapshot>,
    hidden: HashSet<PathBuf>,
}

impl Skipped {
    pub(crate) fn temporary_files(budget: &WorkspaceBudget, namespace_key: &OsStr) -> Self {
        Self {
            writes: Some((budget.clone(), namespace_key.to_os_string())),
            ..Self::default()
        }
    }

    /// `directory` is relative to /workspace or /skills.
    fn contains(&self, directory: &Path, name: &OsStr) -> bool {
        self.names.contains(name)
            || self
                .writes
                .as_ref()
                .is_some_and(|(budget, key)| budget.is_active_temporary(key, name))
            || self.skills.as_ref().is_some_and(|skills| {
                is_dotenv_component(name)
                    || directory.as_os_str().is_empty() && skills.hides(name)
                    || self.hidden.contains(&directory.join(name))
            })
    }
}

pub(crate) struct WalkEntry<'a> {
    pub(crate) parent: &'a Dir,
    pub(crate) name: &'a OsStr,
    /// Starts like the path of the directory that is walked.
    pub(crate) relative: PathBuf,
    pub(crate) file_type: FileType,
    /// The directory itself. A directory is visited twice: together with everything else in its
    /// parent, and again, with this, right before its content.
    pub(crate) opened: Option<&'a Dir>,
}

/// How many subdirectories of one directory a walk remembers. It goes into them before it looks for
/// more, so that a huge directory does not need much memory.
const WALK_BATCH: usize = 1000;

struct WalkFrame {
    directory: Dir,
    relative: PathBuf,
    depth: usize,
    /// `None` after the last entry.
    entries: Option<ReadDir>,
    /// Found, but not walked yet.
    subdirectories: Vec<OsString>,
}

/// Calls `visit` for everything below `root` until `budget` stops it. Links are visited but not
/// followed. Directories that cannot be read are visited without their content, and `budget`
/// remembers them.
pub(crate) fn walk_directory(
    root: Dir,
    relative: PathBuf,
    skipped: &Skipped,
    budget: &mut scan::ScanBudget,
    mut visit: impl FnMut(WalkEntry<'_>, &mut scan::ScanBudget) -> Result<(), RuntimeError>,
) -> Result<(), RuntimeError> {
    let mut stack: Vec<WalkFrame> = Vec::new();
    let mut next = Some((root, relative, 0_usize));

    while budget.check() {
        if let Some((directory, relative, depth)) = next.take() {
            match directory.entries() {
                Ok(entries) => stack.push(WalkFrame {
                    directory,
                    relative,
                    depth,
                    entries: Some(entries),
                    subdirectories: Vec::new(),
                }),
                Err(error) => {
                    budget.unreadable(&relative, &error);
                    if depth == 0 {
                        return Err(io_error("read directory failed", error));
                    }
                }
            }
        }
        let Some(frame) = stack.last_mut() else {
            return Ok(());
        };
        if frame.subdirectories.is_empty() {
            while frame.subdirectories.len() < WALK_BATCH
                && let Some(entries) = &mut frame.entries
            {
                let entry = entries.next().transpose().unwrap_or_else(|error| {
                    budget.unreadable(&frame.relative, &error);
                    None
                });
                let Some(entry) = entry else {
                    frame.entries = None;
                    break;
                };
                let name = entry.file_name();
                // Before they count for the limits.
                if skipped.contains(&frame.relative, &name) {
                    continue;
                }
                if !budget.enter_entry() {
                    return Ok(());
                }
                let mut file_type = entry.file_type().unwrap_or(FileType::unknown());
                // Some file systems do not tell the type together with the name.
                if file_type == FileType::unknown() {
                    match entry.metadata() {
                        Ok(metadata) => file_type = metadata.file_type(),
                        Err(error) => budget.unreadable(&frame.relative.join(&name), &error),
                    }
                }
                let entry = WalkEntry {
                    parent: &frame.directory,
                    name: &name,
                    relative: frame.relative.join(&name),
                    file_type,
                    opened: None,
                };
                visit(entry, budget)?;
                if budget.stopped() {
                    return Ok(());
                }
                if file_type.is_dir() {
                    if frame.depth < scan::GREP_MAX_DEPTH {
                        frame.subdirectories.push(name);
                    } else {
                        budget.skipped(scan::SearchLimit::Depth);
                    }
                }
            }
            frame.subdirectories.reverse();
        }
        if let Some(name) = frame.subdirectories.pop() {
            let relative = frame.relative.join(&name);
            match frame.directory.open_dir_nofollow(&name) {
                Ok(directory) => {
                    let entry = WalkEntry {
                        parent: &frame.directory,
                        name: &name,
                        relative: relative.clone(),
                        file_type: FileType::dir(),
                        opened: Some(&directory),
                    };
                    visit(entry, budget)?;
                    next = Some((directory, relative, frame.depth + 1));
                }
                Err(error) => budget.unreadable(&relative, &error),
            }
        }
        // Only directories in which something is still to be walked stay open.
        if frame.subdirectories.is_empty() && frame.entries.is_none() {
            stack.pop();
        }
    }
    Ok(())
}

/// 0 for everything that is not a regular file.
pub(crate) fn file_len(metadata: &cap_std::fs::Metadata) -> u64 {
    if metadata.is_file() {
        metadata.len()
    } else {
        0
    }
}

/// Returns the metadata of the file that is about to be replaced.
pub(crate) fn check_safe_write_destination(
    parent: &Dir,
    file_name: &OsStr,
    context: &str,
) -> Result<Option<cap_std::fs::Metadata>, RuntimeError> {
    let name = quoted_name(file_name);
    let error = |code, problem| {
        Err(RuntimeError::new(
            code,
            format!("{context}: {name} {problem}"),
        ))
    };
    match parent.symlink_metadata(Path::new(file_name)) {
        Ok(metadata) if metadata.is_symlink() => {
            error(ErrorCode::PathNotAllowed, "is a symbolic link")
        }
        Ok(metadata) if metadata.is_dir() => error(ErrorCode::WrongFileType, "is a directory"),
        Ok(metadata) if !metadata.is_file() => {
            error(ErrorCode::WrongFileType, "is not a regular file")
        }
        Ok(metadata) => Ok(Some(metadata)),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) if source.kind() == io::ErrorKind::InvalidFilename => {
            error(ErrorCode::NameTooLong, "is too long for a file name")
        }
        Err(source) => Err(io_error(context, source)),
    }
}

/// `old` is the file that will be replaced. The new one gets its permissions, but not the setuid,
/// setgid and sticky bits, because these were meant for the old content.
pub(crate) fn create_temporary_file(
    parent: &Dir,
    name: &OsStr,
    old: Option<&cap_std::fs::Metadata>,
) -> io::Result<cap_std::fs::File> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    let file = parent.open_with(Path::new(name), &options)?;
    #[cfg(unix)]
    if let Some(old) = old {
        use cap_std::fs::{Permissions, PermissionsExt as _};

        // Set on the open file: a command could exchange the path, and the umask would remove bits
        // from a mode that is passed to open.
        let mode = Permissions::from_mode(old.permissions().mode() & 0o777);
        if let Err(error) = file.set_permissions(mode) {
            let _ = parent.remove_file(Path::new(name));
            return Err(error);
        }
    }
    #[cfg(not(unix))]
    let _ = old;
    Ok(file)
}

/// Removes a workspace and everything that belongs to it. Returns false when there was none. The
/// caller has locked the namespace.
pub(crate) async fn reset_namespace(state: &AppState, key: &str) -> Result<bool, RuntimeError> {
    // The key is a hash, so the paths below cannot leave the workspace root. If one of them was
    // replaced by a symbolic link, only the link is removed.
    debug_assert!(crate::identity::is_storage_key(key));
    state.execs.forget(key);
    let result = remove_namespace(state, key).await;
    // Also after a failure, because some files may be gone.
    let budget = state.workspace_budget.clone();
    let counted_key = key.to_string();
    tokio::task::spawn_blocking(move || budget.recount(&counted_key))
        .await
        .map_err(|error| RuntimeError::internal("reset workspace failed", error))?;
    result
}

async fn remove_namespace(state: &AppState, key: &str) -> Result<bool, RuntimeError> {
    let workspace_root = state.workspace_root.clone();
    let last_use = state.last_use.clone();
    let key = key.to_string();
    tokio::task::spawn_blocking(move || {
        let root = open_workspace_root(&workspace_root)?;
        let removed = remove_tree(&root, OsStr::new(&key))
            .map_err(|error| RuntimeError::internal("reset workspace failed", error))?;
        match root.open_dir_nofollow(JAILS_DIRECTORY) {
            Ok(jails) => remove_tree(&jails, OsStr::new(&key)).map(|_| ()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
        .map_err(|error| RuntimeError::internal("reset sandbox failed", error))?;
        last_use
            .forget(&workspace_root, &key)
            .map_err(|error| RuntimeError::internal("reset metadata failed", error))?;
        Ok(removed)
    })
    .await
    .map_err(|error| RuntimeError::internal("reset workspace failed", error))?
}
