//! What is known about the workspaces besides their files: the name of the namespace, which the hash
//! does not tell, and when it was used. This is stored next to the workspaces, where commands cannot
//! change it.
use crate::{
    AppState, RuntimeError,
    http::write_workspace_trace,
    identity::{RuntimeIdentity, is_storage_key},
    namespace_gate::{NamespaceLease, spawn_leased_blocking},
    scan::spawn_cancellable_blocking,
    workspace_fs::{adjacent_temporary_name_io, open_private_directory, reset_namespace},
};
use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    io::{self, Read as _, Write as _},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod export;

pub(crate) use export::export_workspace;

pub(crate) const META_DIRECTORY: &str = ".runtime-meta";
/// So that not every request has to write to the disk.
const RECORD_INTERVAL: Duration = Duration::from_secs(60);
const MAX_EXPIRY_INTERVAL: Duration = Duration::from_secs(3600);

#[derive(Serialize, Deserialize)]
struct Metadata {
    /// Empty for the workspace of an older version until it is used again.
    namespace: String,
    created_at_ms: u64,
}

/// Remembers when the workspaces were used. The time is the modification time of the file with the
/// metadata.
#[derive(Clone, Default)]
pub struct LastUse {
    /// What was recorded less than `RECORD_INTERVAL` ago.
    recent: Arc<Mutex<HashMap<String, Instant>>>,
    /// Held while metadata is written. Not taken together with `recent`.
    writing: Arc<Mutex<()>>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WorkspaceInfo {
    namespace: String,
    namespace_hash: String,
    created_at_ms: u64,
    last_used_at_ms: u64,
    active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
}

impl LastUse {
    /// Does nothing if there is no workspace, so call it again after a request that can create one.
    /// Problems do not affect the request.
    pub(crate) async fn record(
        &self,
        state: &AppState,
        identity: &RuntimeIdentity,
        lease: &NamespaceLease,
    ) {
        let key = identity.namespace_key().to_string();
        if lock(&self.recent)
            .get(&key)
            .is_some_and(|recorded| recorded.elapsed() < RECORD_INTERVAL)
        {
            return;
        }
        let last_use = self.clone();
        let root = state.workspace_root.clone();
        let namespace = identity.namespace().to_string();
        let _ = spawn_leased_blocking(Arc::clone(lease), move |_| {
            let result = last_use.update(&root, &key, Some(&namespace));
            if let Err(error) = &result {
                tracing::warn!(%error, "the last use of a workspace could not be recorded");
            }
            if !matches!(result, Ok(false)) {
                let mut recent = lock(&last_use.recent);
                recent.retain(|_, recorded| recorded.elapsed() < RECORD_INTERVAL);
                recent.insert(key, Instant::now());
            }
        })
        .await;
    }

    /// Sets the time of the last use to now. Creates the metadata if necessary and adds the name.
    /// Returns false if there is no workspace. The caller has a lease, so that a reset cannot remove
    /// the workspace meanwhile.
    fn update(&self, root: &Path, key: &str, namespace: Option<&str>) -> io::Result<bool> {
        let workspace = match fs::symlink_metadata(root.join(key)) {
            Ok(workspace) if workspace.is_dir() => workspace,
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let _writing = lock(&self.writing);
        let directory = open_private_directory(root, META_DIRECTORY)?;
        let known = read_metadata(&directory, key)?.map(|(metadata, _)| metadata);
        if known
            .as_ref()
            .is_some_and(|known| namespace.is_none_or(|name| name == known.namespace))
        {
            directory
                .open(file_name(key))?
                .into_std()
                .set_modified(SystemTime::now())?;
            return Ok(true);
        }
        let created_at_ms = known.map_or_else(
            // Not every file system knows when a directory was created.
            || unix_ms(workspace.created().unwrap_or_else(|_| SystemTime::now())),
            |known| known.created_at_ms,
        );
        let metadata = Metadata {
            namespace: namespace.unwrap_or_default().to_string(),
            created_at_ms,
        };
        write_metadata(&directory, key, &metadata)?;
        Ok(true)
    }

    /// Called when a workspace was removed, while the namespace is still locked.
    pub(crate) fn forget(&self, root: &Path, key: &str) -> io::Result<()> {
        lock(&self.recent).remove(key);
        match open_private_directory(root, META_DIRECTORY)?.remove_file(file_name(key)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn file_name(key: &str) -> String {
    format!("{key}.json")
}

/// Also returns the time of the last use. A damaged file counts as missing.
fn read_metadata(directory: &Dir, key: &str) -> io::Result<Option<(Metadata, SystemTime)>> {
    let mut file = match directory.open(file_name(key)) {
        Ok(file) => file.into_std(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut content = Vec::new();
    file.read_to_end(&mut content)?;
    let last_used = file.metadata()?.modified()?;
    Ok(serde_json::from_slice(&content)
        .ok()
        .map(|metadata| (metadata, last_used)))
}

fn write_metadata(directory: &Dir, key: &str, metadata: &Metadata) -> io::Result<()> {
    let name = file_name(key);
    let temporary = adjacent_temporary_name_io(OsStr::new(&name))?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    cap_std::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = directory
        .open_with(&temporary, &options)
        .and_then(|mut file| file.write_all(&serde_json::to_vec(metadata)?))
        .and_then(|()| directory.rename(&temporary, directory, &name));
    if result.is_err() {
        let _ = directory.remove_file(&temporary);
    }
    result
}

/// Removes the metadata of workspaces that do not exist, and what a killed process left behind.
/// Nothing else may use the workspaces.
pub(crate) fn sweep_metadata(root: &Path) -> io::Result<()> {
    let directory = match fs::symlink_metadata(root.join(META_DIRECTORY)) {
        Ok(_) => open_private_directory(root, META_DIRECTORY)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in directory.entries()? {
        let name = entry?.file_name();
        let is_used = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .is_some_and(|key| is_storage_key(key) && root.join(key).is_dir());
        if !is_used {
            directory.remove_file(name)?;
        }
    }
    Ok(())
}

/// The names of the workspaces, sorted.
fn workspace_keys(root: &Path) -> io::Result<Vec<String>> {
    let mut keys = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string()
            && is_storage_key(&name)
            && entry.file_type().is_ok_and(|file_type| file_type.is_dir())
        {
            keys.push(name);
        }
    }
    keys.sort_unstable();
    Ok(keys)
}

/// Returns at most `limit` workspaces after `after`, and the value of `after` for the rest. With
/// `only`, just this one.
pub(crate) async fn list_workspaces(
    state: &AppState,
    only: Option<String>,
    after: Option<String>,
    limit: usize,
    with_usage: bool,
) -> Result<(Vec<WorkspaceInfo>, Option<String>), RuntimeError> {
    let state = state.clone();
    spawn_cancellable_blocking(move |cancel| {
        let mut keys = workspace_keys(&state.workspace_root)?;
        keys.retain(|key| {
            only.as_ref().is_none_or(|only| key == only)
                && after.as_ref().is_none_or(|after| key > after)
        });
        let has_more = keys.len() > limit;
        keys.truncate(limit);
        let next = keys.last().filter(|_| has_more).cloned();
        let mut workspaces = Vec::new();
        for key in keys {
            workspaces.extend(describe(&state, key, with_usage, &cancel)?);
        }
        Ok((workspaces, next))
    })
    .await
    .map_err(io::Error::other)
    .flatten()
    .map_err(|error| RuntimeError::internal("list workspaces failed", error))
}

/// Returns `None` for a workspace that is just being removed.
fn describe(
    state: &AppState,
    key: String,
    with_usage: bool,
    cancel: &AtomicBool,
) -> io::Result<Option<WorkspaceInfo>> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let root = &state.workspace_root;
    let active = state.namespace_gate.is_active(&key);
    let directory = open_private_directory(root, META_DIRECTORY)?;
    let mut known = read_metadata(&directory, &key)?;
    if known.is_none() {
        // The time until it expires begins when it is seen for the first time.
        let Some(_lease) = state.namespace_gate.try_acquire_use(&key) else {
            return Ok(None);
        };
        state.last_use.update(root, &key, None)?;
        known = read_metadata(&directory, &key)?;
    }
    let Some((metadata, last_used)) = known else {
        return Ok(None);
    };
    Ok(Some(WorkspaceInfo {
        namespace: metadata.namespace,
        created_at_ms: metadata.created_at_ms,
        last_used_at_ms: unix_ms(last_used),
        active,
        bytes: with_usage.then(|| state.workspace_budget.namespace_bytes(&key)),
        namespace_hash: key,
    }))
}

/// Deletes the workspaces that were not used for longer than `ttl`. Runs until the runtime stops.
pub async fn expire_workspaces(state: AppState, ttl: Duration) {
    while !state.shutdown.is_cancelled() {
        delete_expired(&state, ttl).await;
        tokio::select! {
            () = state.shutdown.cancelled() => {}
            () = tokio::time::sleep((ttl / 4).min(MAX_EXPIRY_INTERVAL)) => {}
        }
    }
}

pub(crate) async fn delete_expired(state: &AppState, ttl: Duration) {
    let root = state.workspace_root.clone();
    let keys = tokio::task::spawn_blocking(move || workspace_keys(&root))
        .await
        .map_err(io::Error::other)
        .flatten()
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "unused workspaces could not be searched");
            Vec::new()
        });
    for key in keys {
        if state.shutdown.is_cancelled() {
            return;
        }
        expire(state, &key, ttl).await;
    }
}

async fn expire(state: &AppState, key: &str, ttl: Duration) {
    let gate = &state.namespace_gate;
    if gate.is_active(key) {
        // A long request must not end with the deletion of its workspace.
        if let Some(lease) = gate.try_acquire_use(key) {
            touch(state, key, lease).await;
        }
        return;
    }
    if unused_for(state, key).await.is_some_and(|age| age <= ttl) {
        return;
    }
    // Nobody can begin to use it any more.
    let Some(_lease) = gate.try_acquire_reset(key) else {
        return;
    };
    match unused_for(state, key).await {
        None => touch(state, key, ()).await,
        Some(age) if age > ttl => {
            let start = Instant::now();
            let result = reset_namespace(state, key).await;
            if result.is_ok() {
                tracing::info!(namespace_hash = key, "an unused workspace was deleted");
            }
            write_workspace_trace(state, "expire", key, start, result.as_ref().err(), false).await;
        }
        Some(_) => {}
    }
}

/// `None` if nothing is known about the workspace.
async fn unused_for(state: &AppState, key: &str) -> Option<Duration> {
    let root = state.workspace_root.clone();
    let key = key.to_string();
    tokio::task::spawn_blocking(move || {
        let directory = open_private_directory(&root, META_DIRECTORY)?;
        read_metadata(&directory, &key)
    })
    .await
    .map_err(io::Error::other)
    .flatten()
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "the last use of a workspace could not be read");
        None
    })
    // A time in the future counts as now.
    .map(|(_, last_used)| last_used.elapsed().unwrap_or_default())
}

async fn touch<Lease: Send + 'static>(state: &AppState, key: &str, lease: Lease) {
    let last_use = state.last_use.clone();
    let root = state.workspace_root.clone();
    let key = key.to_string();
    let result = tokio::task::spawn_blocking(move || {
        let _lease = lease;
        last_use.update(&root, &key, None)
    })
    .await
    .map_err(io::Error::other)
    .flatten();
    if let Err(error) = result {
        tracing::warn!(%error, "the last use of a workspace could not be recorded");
    }
}
