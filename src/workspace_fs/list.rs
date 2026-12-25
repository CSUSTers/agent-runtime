//! Lists directories and describes files.
use super::{
    ReadTarget, Skipped, hash_file, io_error, join_virtual_path, open_regular_file_nofollow,
    reject_inexact, walk_directory,
};
use crate::{
    AppState, FileInfo, FileType, ListRequest, ListResponse, RuntimeError, StatRequest,
    StatResponse,
    error::ErrorCode,
    identity::RuntimeIdentity,
    namespace_gate::{NamespaceLease, spawn_leased_blocking},
    scan::{GREP_MAX_ELAPSED, ScanBudget, ScanLimits, SearchLimit},
};
use cap_std::fs::{Dir, Metadata};
use std::{
    collections::BinaryHeap,
    ffi::{OsStr, OsString},
    io,
    path::Path,
    sync::{Arc, atomic::AtomicBool},
    time::UNIX_EPOCH,
};

const DEFAULT_LIMIT: usize = 1_000;
const MAX_LIMIT: usize = 10_000;

pub(crate) async fn list_files(
    state: &AppState,
    req: &ListRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<ListResponse, RuntimeError> {
    let invalid = |message: &str| RuntimeError::new(ErrorCode::InvalidArgument, message);
    // The working directory itself.
    let path = if req.path.is_empty() { "." } else { &req.path };
    reject_inexact(&req.common, "path", path)?;
    let target = ReadTarget::resolve(state, &req.common, &identity, path).await?;
    let limit = req.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    if limit == 0 {
        return Err(invalid("limit must be positive"));
    }
    let after = match &req.cursor {
        Some(_) if req.recursive => {
            return Err(invalid("cursor cannot be used together with recursive"));
        }
        Some(cursor) => {
            Some(decode_cursor(cursor).ok_or_else(|| invalid("cursor is not a next_cursor"))?)
        }
        None => None,
    };
    let skipped = target.skipped(&state.workspace_budget, req.exclude.clone())?;
    let recursive = req.recursive;
    spawn_leased_blocking(use_lease, move |cancel| {
        let directory = match target.open_dir(&target.components) {
            // The workspace is created by the first write or command.
            Err(error)
                if error.code == ErrorCode::PathNotFound
                    && target.components.is_empty()
                    && target.namespace_key.is_some() =>
            {
                return Ok(ListResponse {
                    ok: true,
                    ..Default::default()
                });
            }
            result => result?,
        };
        if recursive {
            list_tree(&target, directory, &skipped, limit, cancel)
        } else {
            list_page(&target, &directory, &skipped, after, limit, cancel)
        }
    })
    .await
    .map_err(|error| RuntimeError::internal("list task failed", error))?
}

fn list_tree(
    target: &ReadTarget,
    directory: Dir,
    skipped: &Skipped,
    limit: usize,
    cancel: Arc<AtomicBool>,
) -> Result<ListResponse, RuntimeError> {
    let mut entries = Vec::new();
    let mut budget = ScanBudget::new(ScanLimits::grep(), cancel);
    walk_directory(
        directory,
        target.relative(),
        skipped,
        &mut budget,
        |entry, budget| {
            if entry.opened.is_some() {
                // The second visit of a directory.
                return Ok(());
            }
            if entries.len() == limit {
                budget.stop(SearchLimit::Entries);
                return Ok(());
            }
            match entry.parent.symlink_metadata(entry.name) {
                Ok(metadata) => entries.push(file_info(target, &entry.relative, &metadata)),
                Err(error) => budget.unreadable(&entry.relative, &error),
            }
            Ok(())
        },
    )?;
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ListResponse {
        ok: true,
        entries,
        truncated: !budget.limits_hit().is_empty(),
        next_cursor: None,
    })
}

/// Reads the whole directory for every page, because the order in which the file system returns the
/// names is not defined and can change.
fn list_page(
    target: &ReadTarget,
    directory: &Dir,
    skipped: &Skipped,
    after: Option<Vec<u8>>,
    limit: usize,
    cancel: Arc<AtomicBool>,
) -> Result<ListResponse, RuntimeError> {
    let relative = target.relative();
    let limits = ScanLimits {
        max_scanned_bytes: usize::MAX,
        max_entries: usize::MAX,
        max_elapsed: GREP_MAX_ELAPSED,
    };
    let mut budget = ScanBudget::new(limits, cancel);
    // The first names after the cursor. One more shows whether there is another page.
    let mut names = BinaryHeap::<OsString>::new();
    let read_error = |error| io_error("read directory failed", error);
    for entry in directory.entries().map_err(read_error)? {
        if !budget.check() {
            return Err(RuntimeError::new(
                ErrorCode::DirectoryTooLarge,
                "the directory has too many entries: they cannot be read within 2 seconds",
            ));
        }
        let name = entry.map_err(read_error)?.file_name();
        if after
            .as_deref()
            .is_some_and(|after| name.as_encoded_bytes() <= after)
            || skipped.contains(&relative, &name)
        {
            continue;
        }
        names.push(name);
        if names.len() > limit + 1 {
            names.pop();
        }
    }
    let mut names = names.into_sorted_vec();
    let truncated = names.len() > limit;
    names.truncate(limit);
    let next_cursor = names
        .last()
        .filter(|_| truncated)
        .map(|name| crate::hex_string(name.as_encoded_bytes()));
    let mut entries = Vec::with_capacity(names.len());
    for name in &names {
        match directory.symlink_metadata(name) {
            Ok(metadata) => entries.push(file_info(target, &relative.join(name), &metadata)),
            // Removed in the meantime.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(read_error(error)),
        }
    }
    Ok(ListResponse {
        ok: true,
        entries,
        truncated,
        next_cursor,
    })
}

fn decode_cursor(cursor: &str) -> Option<Vec<u8>> {
    let digit = |byte: u8| (byte as char).to_digit(16).map(|digit| digit as u8);
    cursor
        .as_bytes()
        .chunks(2)
        .map(|pair| match pair {
            [high, low] => Some(digit(*high)? << 4 | digit(*low)?),
            _ => None,
        })
        .collect()
}

fn file_info(target: &ReadTarget, relative: &Path, metadata: &Metadata) -> FileInfo {
    let mut path = join_virtual_path(target.virtual_root(), relative);
    if path.ends_with(char::is_whitespace) {
        // Requests remove spaces from the end of a path, but not the ones before a slash.
        path.push('/');
    }
    FileInfo {
        path,
        addressable: relative.iter().all(is_addressable),
        file_type: file_type(metadata),
        size: metadata.is_file().then(|| metadata.len()),
        mtime_ms: mtime_ms(metadata),
    }
}

/// Paths in requests are UTF-8, and a backslash in them means a slash.
fn is_addressable(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| !name.contains('\\'))
}

fn file_type(metadata: &Metadata) -> FileType {
    if metadata.is_file() {
        FileType::File
    } else if metadata.is_dir() {
        FileType::Dir
    } else if metadata.is_symlink() {
        FileType::Symlink
    } else {
        FileType::Other
    }
}

fn mtime_ms(metadata: &Metadata) -> i64 {
    let Ok(modified) = metadata.modified() else {
        return 0;
    };
    match modified.into_std().duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_millis() as i64,
        Err(before) => -(before.duration().as_millis() as i64),
    }
}

pub(crate) async fn stat_file(
    state: &AppState,
    req: &StatRequest,
    identity: RuntimeIdentity,
    use_lease: NamespaceLease,
) -> Result<StatResponse, RuntimeError> {
    reject_inexact(&req.common, "path", &req.path)?;
    let target = ReadTarget::resolve(state, &req.common, &identity, &req.path).await?;
    let with_sha256 = req.sha256;
    spawn_leased_blocking(use_lease, move |cancel| {
        match describe(&target, with_sha256, &cancel) {
            Err(error) if error.code == ErrorCode::PathNotFound => Ok(StatResponse {
                ok: true,
                ..Default::default()
            }),
            result => result,
        }
    })
    .await
    .map_err(|error| RuntimeError::internal("stat task failed", error))?
}

fn describe(
    target: &ReadTarget,
    with_sha256: bool,
    cancel: &AtomicBool,
) -> Result<StatResponse, RuntimeError> {
    let failed = |error: io::Error| io_error("stat failed", error);
    let (metadata, sha256) = match target.open_parent()? {
        None => (target.open_dir(&[])?.dir_metadata().map_err(failed)?, None),
        Some((parent, name)) => {
            let metadata = parent.symlink_metadata(name).map_err(failed)?;
            let sha256 = (with_sha256 && metadata.is_file())
                .then(|| {
                    open_regular_file_nofollow(&parent, name)
                        .and_then(|file| hash_file(file, cancel))
                        .map_err(failed)
                })
                .transpose()?;
            (metadata, sha256)
        }
    };
    Ok(StatResponse {
        ok: true,
        exists: true,
        file_type: Some(file_type(&metadata)),
        size: metadata.is_file().then(|| metadata.len()),
        mtime_ms: Some(mtime_ms(&metadata)),
        executable: metadata.is_file().then(|| is_executable(&metadata)),
        sha256,
    })
}

#[cfg(unix)]
fn is_executable(metadata: &Metadata) -> bool {
    use cap_std::fs::PermissionsExt as _;

    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &Metadata) -> bool {
    false
}
