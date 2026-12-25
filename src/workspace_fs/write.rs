//! Replaces files. Readers see the complete old or the complete new content, because the new
//! content goes to a temporary file that is renamed at the end.
use super::{
    check_safe_write_destination, create_temporary_file, hash_file, io_error, join_virtual_path,
    open_regular_file_nofollow, open_workspace_file_parent_nofollow, sync_cap_directory,
    workspace_host_path, workspace_relative_path, workspace_write_components,
};
use crate::{
    AppState, CommonRequest, EditRequest, RuntimeError, TextResponse, WriteBytesResponse,
    WriteRequest,
    error::ErrorCode,
    identity::RuntimeIdentity,
    namespace_gate::{NamespaceLease, spawn_leased_blocking},
    scan::spawn_cancellable_blocking,
    workspace_budget::{ReplaceReservation, WorkspaceBudget},
};
use axum::body::Body;
use cap_std::fs::Dir;
use diffy::Patch;
use futures_util::StreamExt as _;
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

const MAX_EDIT_FILE_BYTES: u64 = 16 * 1024 * 1024;

struct WriteTarget {
    workspace_root: PathBuf,
    namespace_key: String,
    components: Vec<OsString>,
    path: PathBuf,
    budget: WorkspaceBudget,
    expected_sha256: Option<String>,
}

impl WriteTarget {
    fn new(
        state: &AppState,
        common: &CommonRequest,
        identity: &RuntimeIdentity,
        path: &str,
        expected_sha256: Option<String>,
    ) -> Result<Self, RuntimeError> {
        let components = workspace_write_components(state, common, path)?;
        if let Some(expected) = &expected_sha256
            && !(expected.len() == 64 && expected.bytes().all(|byte| byte.is_ascii_hexdigit()))
        {
            return Err(RuntimeError::new(
                ErrorCode::InvalidArgument,
                "expected_sha256 must have 64 hexadecimal digits",
            ));
        }
        Ok(Self {
            path: workspace_host_path(state, identity.namespace_key(), &components),
            workspace_root: state.workspace_root.clone(),
            namespace_key: identity.namespace_key().to_string(),
            components,
            budget: state.workspace_budget.clone(),
            expected_sha256: expected_sha256.map(|expected| expected.to_ascii_lowercase()),
        })
    }

    /// The destination has to be registered before anything is opened or compared: until then
    /// another request can replace the file.
    fn register(&self) -> Result<ReplaceReservation, RuntimeError> {
        Ok(self.budget.begin_replace(&self.path)?)
    }

    fn open_parent(&self, create: bool) -> Result<(Dir, OsString), RuntimeError> {
        open_workspace_file_parent_nofollow(
            &self.workspace_root,
            &self.namespace_key,
            &self.components,
            create,
        )
        .map_err(|error| self.missing_is_changed(error))
    }

    /// Registers the destination, compares it with the expected content and prepares its
    /// replacement. `cancel` ends the comparison.
    fn open(
        &self,
        context: &'static str,
        cancel: &AtomicBool,
    ) -> Result<AtomicReplace, RuntimeError> {
        let reservation = self.register()?;
        let (parent, file_name) = self.open_parent(self.expected_sha256.is_none())?;
        if self.expected_sha256.is_some() {
            // Reports a directory or a link as such, and not as content that has changed.
            check_safe_write_destination(&parent, &file_name, context)?;
            let actual = open_regular_file_nofollow(&parent, &file_name)
                .and_then(|file| hash_file(file, cancel))
                .map_err(|error| self.missing_is_changed(io_error(context, error)))?;
            self.check_content(&actual)?;
        }
        AtomicReplace::open(context, parent, file_name, reservation)
    }

    fn check_content(&self, actual_sha256: &str) -> Result<(), RuntimeError> {
        match &self.expected_sha256 {
            Some(expected) if expected != actual_sha256 => Err(RuntimeError::new(
                ErrorCode::ContentChanged,
                format!("the content of the file has changed: its SHA-256 is {actual_sha256}"),
            )),
            _ => Ok(()),
        }
    }

    fn missing_is_changed(&self, error: RuntimeError) -> RuntimeError {
        if self.expected_sha256.is_some() && error.code == ErrorCode::PathNotFound {
            return RuntimeError::new(
                ErrorCode::ContentChanged,
                "the file does not exist any more",
            );
        }
        error
    }
}

fn hash_bytes(bytes: &[u8]) -> String {
    crate::hex_string(&Sha256::digest(bytes))
}

/// Dropping it without a commit removes the temporary file and then releases the reservation. In
/// the other order, a measurement could count the file.
struct AtomicReplace {
    context: &'static str,
    parent: Dir,
    file_name: OsString,
    temporary: OsString,
    file: cap_std::fs::File,
    total: u64,
    committed: bool,
    reservation: ReplaceReservation,
}

impl AtomicReplace {
    fn open(
        context: &'static str,
        parent: Dir,
        file_name: OsString,
        reservation: ReplaceReservation,
    ) -> Result<Self, RuntimeError> {
        let old = check_safe_write_destination(&parent, &file_name, context)?;
        let temporary = reservation.temporary_name().to_os_string();
        let file = create_temporary_file(&parent, &temporary, old.as_ref())
            .map_err(|error| io_error(context, error))?;
        Ok(Self {
            context,
            parent,
            file_name,
            temporary,
            file,
            total: 0,
            committed: false,
            reservation,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), RuntimeError> {
        let len = bytes.len() as u64;
        self.total += len;
        self.reservation.reserve_total(self.total)?;
        self.file
            .write_all(bytes)
            .map_err(|error| io_error(self.context, error))?;
        self.reservation.written(len);
        Ok(())
    }

    fn commit(mut self) -> Result<(), RuntimeError> {
        self.file
            .sync_all()
            .map_err(|error| io_error(self.context, error))?;
        self.reservation.commit(|| {
            // Commands can change the destination at any time.
            check_safe_write_destination(&self.parent, &self.file_name, self.context)?;
            self.parent
                .rename(
                    Path::new(&self.temporary),
                    &self.parent,
                    Path::new(&self.file_name),
                )
                .map_err(|error| io_error(self.context, error))
        })?;
        self.committed = true;
        // The file is complete and visible. Some file systems cannot sync a directory at all.
        if let Err(error) = sync_cap_directory(&self.parent) {
            tracing::warn!(%error, "the directory of a written file could not be synced");
        }
        Ok(())
    }
}

impl Drop for AtomicReplace {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.parent.remove_file(Path::new(&self.temporary));
        }
    }
}

fn written_response(bytes: usize, sha256: String) -> TextResponse {
    TextResponse {
        ok: true,
        bytes,
        sha256,
        ..Default::default()
    }
}

pub(crate) async fn write_file(
    state: &AppState,
    req: WriteRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<TextResponse, RuntimeError> {
    let target = WriteTarget::new(
        state,
        &req.common,
        &identity,
        &req.path,
        req.expected_sha256,
    )?;
    let content = req.content;
    spawn_leased_blocking(use_lease, move |cancel| {
        let mut replace = target.open("write failed", &cancel)?;
        replace.write(content.as_bytes())?;
        replace.commit()?;
        Ok(written_response(
            content.len(),
            hash_bytes(content.as_bytes()),
        ))
    })
    .await
    .map_err(|error| RuntimeError::internal("workspace write task failed", error))?
}

pub(crate) async fn edit_file(
    state: &AppState,
    req: EditRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<TextResponse, RuntimeError> {
    let target = WriteTarget::new(
        state,
        &req.common,
        &identity,
        &req.path,
        req.expected_sha256,
    )?;
    let change = Change::from_request(req.patch, req.old_string, req.new_string, req.replace_all)?;
    // One blocking task from the registration to the rename: when the client disconnects, the edit
    // is completed and no other request can write the file before.
    spawn_leased_blocking(use_lease, move |_| {
        let reservation = target.register()?;
        let (parent, file_name) = target.open_parent(false)?;
        let original =
            read_original(&parent, &file_name).map_err(|error| target.missing_is_changed(error))?;
        if target.expected_sha256.is_some() {
            target.check_content(&hash_bytes(original.as_bytes()))?;
        }
        let (edited, replacements) = change.apply(&original)?;
        let mut replace =
            AtomicReplace::open("write edited file failed", parent, file_name, reservation)?;
        replace.write(edited.as_bytes())?;
        replace.commit()?;
        Ok(TextResponse {
            replacements,
            ..written_response(edited.len(), hash_bytes(edited.as_bytes()))
        })
    })
    .await
    .map_err(|error| RuntimeError::internal("workspace edit task failed", error))?
}

enum Change {
    Patch(String),
    Text { old: String, new: String, all: bool },
}

impl Change {
    fn from_request(
        patch: Option<String>,
        old: Option<String>,
        new: Option<String>,
        all: bool,
    ) -> Result<Self, RuntimeError> {
        match (patch, old, new) {
            (Some(patch), None, None) => Ok(Self::Patch(patch)),
            (None, Some(old), Some(new)) if !old.is_empty() => Ok(Self::Text { old, new, all }),
            (None, Some(_), Some(_)) => Err(RuntimeError::new(
                ErrorCode::InvalidArgument,
                "old_string is empty",
            )),
            _ => Err(RuntimeError::new(
                ErrorCode::InvalidArgument,
                "either patch, or both old_string and new_string are required",
            )),
        }
    }

    /// Also returns the number of replacements.
    fn apply(&self, original: &str) -> Result<(String, Option<usize>), RuntimeError> {
        let (old, new, all) = match self {
            Self::Patch(patch) => {
                let edited = diffy::apply(original, &parse_patch(patch)?).map_err(|error| {
                    RuntimeError::new(
                        ErrorCode::PatchConflict,
                        format!("apply patch failed: {error}"),
                    )
                })?;
                return Ok((edited, None));
            }
            Self::Text { old, new, all } => (old, new, all),
        };
        let matches = original.matches(old.as_str()).count();
        if matches == 0 {
            return Err(RuntimeError::new(
                ErrorCode::PatchConflict,
                "old_string not found",
            ));
        }
        if matches > 1 && !all {
            return Err(RuntimeError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "old_string matches {matches} places; add more of the text around it, or set \
                     replace_all"
                ),
            ));
        }
        // A short text that is found often and replaced by a long one could need any amount of
        // memory.
        let edited_len =
            (original.len() - matches * old.len()) as u128 + matches as u128 * new.len() as u128;
        if edited_len > u128::from(MAX_EDIT_FILE_BYTES) {
            return Err(RuntimeError::new(
                ErrorCode::FileTooLarge,
                format!("edit failed: the new file would exceed {MAX_EDIT_FILE_BYTES} bytes"),
            ));
        }
        Ok((original.replace(old, new), Some(matches)))
    }
}

fn read_original(parent: &Dir, file_name: &OsStr) -> Result<String, RuntimeError> {
    let read_error = |error| io_error("read before edit failed", error);
    let file = open_regular_file_nofollow(parent, file_name).map_err(read_error)?;
    let mut raw = Vec::new();
    file.take(MAX_EDIT_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(read_error)?;
    if raw.len() as u64 > MAX_EDIT_FILE_BYTES {
        return Err(RuntimeError::new(
            ErrorCode::FileTooLarge,
            format!("edit failed: file exceeds max edit size {MAX_EDIT_FILE_BYTES}"),
        ));
    }
    String::from_utf8(raw).map_err(|_| {
        RuntimeError::new(
            ErrorCode::NotUtf8,
            "read before edit failed: file is not valid UTF-8",
        )
    })
}

/// diffy ignores text around the hunks. This also rejects changes that it would ignore because a
/// hunk header is wrong.
fn parse_patch(text: &str) -> Result<Patch<'_, str>, RuntimeError> {
    let invalid = |message: String| RuntimeError::new(ErrorCode::InvalidPatch, message);
    let patch =
        Patch::from_str(text).map_err(|error| invalid(format!("invalid unified diff: {error}")))?;
    let mut lines = text.lines().enumerate().peekable();
    let ignored = |number: usize| {
        invalid(format!(
            "invalid unified diff: line {} belongs to no hunk; check the line numbers and counts in \
             the hunk headers, which look like `@@ -1,5 +1,5 @@`",
            number + 1
        ))
    };
    while let Some((number, line)) = lines.next_if(|(_, line)| !line.starts_with("@@ ")) {
        if line.starts_with("@@") {
            return Err(ignored(number));
        }
    }
    if patch.hunks().is_empty() {
        return Err(invalid(
            "invalid unified diff: it has no hunk that starts with a line like `@@ -1,5 +1,5 @@`"
                .to_string(),
        ));
    }
    for hunk in patch.hunks() {
        // The header, the lines, and "\ No newline at end of file", which is not in `lines()`.
        let mut remaining = 1 + hunk.lines().len();
        while lines
            .next_if(|(_, line)| remaining > 0 || line.starts_with('\\'))
            .is_some_and(|(_, line)| {
                remaining -= usize::from(!line.starts_with('\\'));
                true
            })
        {}
    }
    match lines.find(|(_, line)| {
        // `git format-patch` ends with a signature after a line "-- ".
        line.starts_with("@@") || line.starts_with('+') || line.starts_with('-') && *line != "-- "
    }) {
        Some((number, _)) => Err(ignored(number)),
        None => Ok(patch),
    }
}

struct Upload {
    replace: AtomicReplace,
    // Dropped after `replace`, so the namespace stays in use until the temporary file is gone.
    use_lease: NamespaceLease,
}

/// Moves the cleanup of an unfinished upload to a blocking thread.
struct UploadGuard(Option<Upload>);

impl UploadGuard {
    async fn abort(mut self) {
        let upload = self.0.take();
        let _ = tokio::task::spawn_blocking(move || drop(upload)).await;
    }
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        if let Some(upload) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || drop(upload));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_workspace_bytes_stream(
    state: &AppState,
    common: &CommonRequest,
    raw_path: &str,
    max_bytes: u64,
    expected_sha256: Option<String>,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
    body: Body,
) -> Result<WriteBytesResponse, RuntimeError> {
    let target = WriteTarget::new(state, common, &identity, raw_path, expected_sha256)?;
    let path = join_virtual_path("/workspace", &workspace_relative_path(&target.components));
    let upload = spawn_cancellable_blocking(move |cancel| {
        Ok::<_, RuntimeError>(Upload {
            replace: target.open("write_bytes failed", &cancel)?,
            use_lease,
        })
    })
    .await
    .map_err(|error| RuntimeError::internal("workspace write_bytes setup failed", error))??;

    let mut guard = UploadGuard(Some(upload));
    let sha256 = match receive_body(state, &mut guard, body, max_bytes).await {
        Ok(sha256) => sha256,
        Err(error) => {
            guard.abort().await;
            return Err(error);
        }
    };
    let Upload { replace, use_lease } = guard.0.take().expect("the body was received");
    let bytes_written = replace.total;
    tokio::task::spawn_blocking(move || {
        let _use_lease = use_lease;
        replace.commit()
    })
    .await
    .map_err(|error| RuntimeError::internal("workspace write_bytes commit task failed", error))??;
    Ok(WriteBytesResponse {
        ok: true,
        path,
        bytes_written,
        sha256,
    })
}

/// Returns the SHA-256 of the body.
async fn receive_body(
    state: &AppState,
    guard: &mut UploadGuard,
    body: Body,
    max_bytes: u64,
) -> Result<String, RuntimeError> {
    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut received = 0_u64;
    loop {
        let next = tokio::select! {
            biased;
            () = state.shutdown.cancelled() => return Err(RuntimeError::new(
                ErrorCode::BodyIncomplete,
                "write_bytes failed: the runtime is shutting down",
            )),
            next = tokio::time::timeout(state.transfer_idle_timeout, stream.next()) => next,
        };
        let Some(chunk) = next.map_err(|_| {
            RuntimeError::new(
                ErrorCode::BodyTimeout,
                format!(
                    "write_bytes failed: no data was received for {} seconds",
                    state.transfer_idle_timeout.as_secs()
                ),
            )
        })?
        else {
            break;
        };
        let chunk = chunk.map_err(|error| {
            RuntimeError::new(
                ErrorCode::BodyIncomplete,
                format!("write_bytes failed: read request body: {error}"),
            )
        })?;
        received = received.saturating_add(chunk.len() as u64);
        if received > max_bytes {
            return Err(RuntimeError::new(
                ErrorCode::BodyTooLarge,
                format!("write_bytes failed: body exceeds max_bytes {max_bytes}"),
            ));
        }
        let mut upload = guard.0.take().expect("every chunk puts the upload back");
        let bytes = chunk.clone();
        let write = tokio::task::spawn_blocking(move || {
            let result = upload.replace.write(&bytes);
            (upload, result)
        });
        // Hashing the chunk while it is written makes large uploads faster.
        hasher.update(&chunk);
        let (upload, result) = write.await.map_err(|error| {
            RuntimeError::internal("workspace write_bytes write task failed", error)
        })?;
        guard.0 = Some(upload);
        result?;
    }
    Ok(crate::hex_string(&hasher.finalize()))
}
