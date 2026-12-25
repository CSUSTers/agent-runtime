use crate::{
    error::{ErrorCode, RuntimeError},
    scan::{ScanBudget, ScanLimits},
    workspace_fs::{
        Skipped, adjacent_temporary_name_io, file_len, is_temporary_name, walk_directory,
    },
};
use cap_fs_ext::DirExt as _;
use cap_std::{ambient_authority, fs::Dir};
use std::{
    collections::{BTreeMap, HashMap},
    ffi::{OsStr, OsString},
    fmt, fs, io,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

type CapacityProbe = dyn Fn(&Path) -> io::Result<u64> + Send + Sync;

/// Keeps the size of every namespace in memory, so that a write does not have to walk the files of
/// other namespaces. Commands are not limited. Their namespace is measured again when they have
/// ended.
#[derive(Clone)]
pub struct WorkspaceBudget {
    inner: Arc<BudgetInner>,
}

struct BudgetInner {
    root: PathBuf,
    max_bytes: u64,
    capacity_probe: Arc<CapacityProbe>,
    /// Whether the namespaces that existed at the start have been measured.
    measured: Mutex<bool>,
    /// Never held while files are walked. Taken after `Account::files`.
    state: Mutex<BudgetState>,
}

struct BudgetState {
    accounts: HashMap<OsString, Account>,
    namespace_max_bytes: u64,
    /// Sum of all `Account::charge`.
    charged: u128,
    /// Bytes that are reserved but not written to the disk yet.
    unwritten: u64,
}

/// One entry of the workspace root.
struct Account {
    /// Size of the finished files.
    used: u64,
    /// By how much the active replacements will increase `used`.
    reserved: u64,
    /// The destinations of the active replacements and the names of their temporary files.
    replacements: BTreeMap<PathBuf, OsString>,
    running_commands: usize,
    /// `used` may be wrong.
    stale: bool,
    /// Some files are too deep to be counted, or nobody can read their directory. A request that
    /// changes one of them makes `used` wrong.
    is_incomplete: bool,
    /// Counts what can make a measurement worthless while it runs.
    changes: u64,
    /// Number of measurements that were started.
    measurements: u64,
    /// Held while the files are measured, and while a replacement or a reset changes them.
    files: Arc<Mutex<()>>,
}

impl Default for Account {
    fn default() -> Self {
        Self {
            used: 0,
            reserved: 0,
            replacements: BTreeMap::new(),
            running_commands: 0,
            stale: true,
            is_incomplete: false,
            changes: 0,
            measurements: 0,
            files: Arc::default(),
        }
    }
}

impl Account {
    /// What the namespace takes from the total quota. Commands can exceed the limit of their
    /// namespace, but this must not take space from the others.
    fn charge(&self, namespace_max_bytes: u64) -> u64 {
        self.used
            .saturating_add(self.reserved)
            .min(namespace_max_bytes)
    }
}

impl BudgetState {
    fn account(&mut self, key: &OsStr) -> &mut Account {
        self.accounts.entry(key.to_os_string()).or_default()
    }

    /// Every change of `used` or `reserved` goes through this function.
    fn update(&mut self, key: &OsStr, change: impl FnOnce(&mut Account)) {
        let limit = self.namespace_max_bytes;
        let account = self.account(key);
        let before = account.charge(limit);
        change(account);
        let after = account.charge(limit);
        self.charged = self.charged - u128::from(before) + u128::from(after);
    }
}

pub struct ReplaceReservation {
    inner: Arc<BudgetInner>,
    key: OsString,
    destination: PathBuf,
    temporary_name: OsString,
    old_len: u64,
    new_len: u64,
    growth: u64,
    reserved_temp: u64,
    written: u64,
    active: bool,
}

pub type Reservation = ReplaceReservation;

/// Marks a command as running in a namespace. Must be dropped after all of its processes are gone.
pub(crate) struct RunningCommand {
    budget: WorkspaceBudget,
    key: OsString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceBudgetError {
    kind: WorkspaceBudgetErrorKind,
    source: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkspaceBudgetErrorKind {
    InvalidLimit,
    InvalidPath,
    DestinationBusy,
    PathBusy,
    Inspect,
    NamespaceCapacity,
    LogicalCapacity,
    FilesystemCapacity,
}

impl WorkspaceBudget {
    pub fn new(root: impl AsRef<Path>, max_bytes: u64) -> Result<Self, WorkspaceBudgetError> {
        Self::with_namespace_limit(root, max_bytes, max_bytes)
    }

    pub fn with_namespace_limit(
        root: impl AsRef<Path>,
        max_bytes: u64,
        namespace_max_bytes: u64,
    ) -> Result<Self, WorkspaceBudgetError> {
        Self::build(
            root.as_ref(),
            max_bytes,
            namespace_max_bytes,
            Arc::new(available_space),
        )
    }

    pub fn with_capacity_probe(
        root: impl AsRef<Path>,
        max_bytes: u64,
        capacity_probe: Arc<CapacityProbe>,
    ) -> Result<Self, WorkspaceBudgetError> {
        Self::build(root.as_ref(), max_bytes, max_bytes, capacity_probe)
    }

    fn build(
        root: &Path,
        max_bytes: u64,
        namespace_max_bytes: u64,
        capacity_probe: Arc<CapacityProbe>,
    ) -> Result<Self, WorkspaceBudgetError> {
        if max_bytes == 0 || namespace_max_bytes == 0 {
            return Err(WorkspaceBudgetError::new(
                WorkspaceBudgetErrorKind::InvalidLimit,
            ));
        }
        let root = if root.is_absolute() {
            root.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(WorkspaceBudgetError::inspect)?
                .join(root)
        };
        fs::create_dir_all(&root).map_err(WorkspaceBudgetError::inspect)?;
        if fs::symlink_metadata(&root)
            .map_err(WorkspaceBudgetError::inspect)?
            .file_type()
            .is_symlink()
        {
            return Err(WorkspaceBudgetError::new(
                WorkspaceBudgetErrorKind::InvalidPath,
            ));
        }
        Ok(Self {
            inner: Arc::new(BudgetInner {
                root,
                max_bytes,
                capacity_probe,
                measured: Mutex::new(false),
                state: Mutex::new(BudgetState {
                    accounts: HashMap::new(),
                    namespace_max_bytes,
                    charged: 0,
                    unwritten: 0,
                }),
            }),
        })
    }

    /// Measures the namespaces that existed before the start. Later calls do nothing.
    pub fn measure(&self) {
        let mut measured = lock(&self.inner.measured);
        if *measured {
            return;
        }
        match fs::read_dir(&self.inner.root) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    if !is_reserved_entry(&entry.file_name()) {
                        self.refresh(&entry.file_name());
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "workspace root could not be measured"),
        }
        *measured = true;
    }

    /// Registers `path` as the only active replacement of this file and chooses the name of its
    /// temporary file. Can take as long as a walk through the files of the namespace.
    pub fn begin_replace(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<ReplaceReservation, WorkspaceBudgetError> {
        let (key, destination) = self.checked_path(path.as_ref())?;
        self.measure();
        self.refresh(&key);
        let temporary_name =
            adjacent_temporary_name_io(destination.file_name().unwrap_or_default())
                .map_err(WorkspaceBudgetError::inspect)?;
        let files = Arc::clone(&lock(&self.inner.state).account(&key).files);
        {
            // Waits for `change_files`, so that the file is not created in a directory that is
            // just being deleted.
            let _files = lock(&files);
            let mut state = lock(&self.inner.state);
            let account = state.account(&key);
            if account.replacements.contains_key(&destination) {
                return Err(WorkspaceBudgetError::new(
                    WorkspaceBudgetErrorKind::DestinationBusy,
                ));
            }
            account
                .replacements
                .insert(destination.clone(), temporary_name.clone());
        }
        Ok(ReplaceReservation {
            inner: Arc::clone(&self.inner),
            old_len: regular_file_len(&destination),
            key,
            destination,
            temporary_name,
            new_len: 0,
            growth: 0,
            reserved_temp: 0,
            written: 0,
            active: true,
        })
    }

    pub fn reserve_replace(
        &self,
        path: impl AsRef<Path>,
        new_len: u64,
    ) -> Result<ReplaceReservation, WorkspaceBudgetError> {
        let mut reservation = self.begin_replace(path)?;
        reservation.reserve_total(new_len)?;
        Ok(reservation)
    }

    pub fn root(&self) -> &Path {
        &self.inner.root
    }

    pub fn max_bytes(&self) -> u64 {
        self.inner.max_bytes
    }

    /// The size of all workspaces as far as it is known, without measuring anything.
    pub fn used_bytes(&self) -> u64 {
        lock(&self.inner.state)
            .accounts
            .values()
            .fold(0, |total, account| total.saturating_add(account.used))
    }

    /// The size of one workspace. Walks its files if commands could have changed them.
    pub(crate) fn namespace_bytes(&self, namespace_key: &str) -> u64 {
        let key = OsStr::new(namespace_key);
        self.refresh(key);
        lock(&self.inner.state).account(key).used
    }

    pub(crate) fn command_started(&self, namespace_key: &str) -> RunningCommand {
        let key = OsString::from(namespace_key);
        let mut state = lock(&self.inner.state);
        let account = state.account(&key);
        account.running_commands += 1;
        account.changes += 1;
        account.stale = true;
        RunningCommand {
            budget: self.clone(),
            key,
        }
    }

    /// Measures a namespace whose files were removed or changed.
    pub(crate) fn recount(&self, namespace_key: &str) {
        let key = OsStr::new(namespace_key);
        {
            let mut state = lock(&self.inner.state);
            let account = state.account(key);
            account.changes += 1;
            account.stale = true;
        }
        self.refresh(key);
        // Do not remember every namespace that ever existed.
        let mut state = lock(&self.inner.state);
        if state.accounts.get(key).is_some_and(|account| {
            account.used == 0
                && account.replacements.is_empty()
                && account.running_commands == 0
                && Arc::strong_count(&account.files) == 1
        }) {
            state.accounts.remove(key);
        }
    }

    /// Runs `change`, which removes or moves files, and subtracts the size that it returns. Fails if
    /// something at or below `paths` is being replaced. No replacement can begin or end meanwhile.
    pub(crate) fn change_files(
        &self,
        namespace_key: &str,
        paths: &[&Path],
        change: impl FnOnce() -> Result<u64, RuntimeError>,
    ) -> Result<u64, RuntimeError> {
        let key = OsStr::new(namespace_key);
        let files = Arc::clone(&lock(&self.inner.state).account(key).files);
        let _files = lock(&files);
        let is_busy = |(destination, temporary): (&PathBuf, &OsString)| {
            paths.iter().any(|path| {
                destination.starts_with(path) || path.file_name() == Some(temporary.as_os_str())
            })
        };
        if lock(&self.inner.state)
            .account(key)
            .replacements
            .iter()
            .any(is_busy)
        {
            return Err(WorkspaceBudgetError::new(WorkspaceBudgetErrorKind::PathBusy).into());
        }
        let removed = change()?;
        lock(&self.inner.state).update(key, |account| {
            account.used = account.used.saturating_sub(removed);
            account.stale |= account.is_incomplete;
        });
        Ok(removed)
    }

    /// Whether a write that has not ended uses this name in the namespace for its content. The name
    /// is unique, and a command can move the directory of the file.
    pub(crate) fn is_active_temporary(&self, key: &OsStr, name: &OsStr) -> bool {
        is_temporary_name(name)
            && lock(&self.inner.state)
                .account(key)
                .replacements
                .values()
                .any(|temporary| temporary == name)
    }

    fn refresh(&self, key: &OsStr) {
        let (files, seen) = {
            let mut state = lock(&self.inner.state);
            let account = state.account(key);
            if !account.stale {
                return;
            }
            (Arc::clone(&account.files), account.measurements)
        };
        let _files = lock(&files);
        let changes = {
            let mut state = lock(&self.inner.state);
            let account = state.account(key);
            // While a command runs the account stays stale. A measurement that started after this
            // request is good enough then.
            if !account.stale || account.measurements > seen {
                return;
            }
            account.measurements += 1;
            account.is_incomplete = false;
            (account.running_commands == 0).then_some(account.changes)
        };
        let used = self.measure_files(key);
        lock(&self.inner.state).update(key, |account| {
            account.used = used;
            if changes == Some(account.changes) {
                account.stale = false;
            }
        });
    }

    fn measure_files(&self, key: &OsStr) -> u64 {
        let path = self.inner.root.join(key);
        // Usually 0: the entries of the workspace root are directories.
        let len = regular_file_len(&path);
        let directory = Dir::open_ambient_dir(&self.inner.root, ambient_authority())
            .and_then(|root| root.open_dir_nofollow(key));
        self.tree_size(key, directory, path).saturating_add(len)
    }

    /// The size of all files in `directory`, which belongs to the namespace `key`. `path` is where
    /// the operator finds it. Temporary files do not count: their space is reserved already.
    pub(crate) fn tree_size(&self, key: &OsStr, directory: io::Result<Dir>, path: PathBuf) -> u64 {
        let mut total = 0_u64;
        let mut scan = ScanBudget::new(ScanLimits::unlimited(), Arc::default());
        let skipped = Skipped::temporary_files(self, key);
        match directory {
            Err(error) => scan.unreadable(&path, &error),
            Ok(directory) => {
                // Fails when `directory` cannot be read, which `scan` remembers as well.
                let _ = walk_directory(directory, path, &skipped, &mut scan, |entry, scan| {
                    if entry.file_type.is_file() {
                        match entry.parent.symlink_metadata(entry.name) {
                            Ok(metadata) => total = total.saturating_add(file_len(&metadata)),
                            Err(error) => scan.unreadable(&entry.relative, &error),
                        }
                    }
                    Ok(())
                });
            }
        }
        if scan.warn_if_incomplete(
            &key.to_string_lossy(),
            "part of a workspace is missing in its size",
        ) {
            lock(&self.inner.state).account(key).is_incomplete = true;
        }
        total
    }

    /// The first component below the root is the key of the account.
    fn checked_path(&self, path: &Path) -> Result<(OsString, PathBuf), WorkspaceBudgetError> {
        let path = self.inner.root.join(path);
        let mut components = path
            .strip_prefix(&self.inner.root)
            .unwrap_or(Path::new(""))
            .components();
        let key = components.next();
        match key {
            Some(Component::Normal(key))
                if components.all(|component| matches!(component, Component::Normal(_))) =>
            {
                Ok((key.to_os_string(), path.clone()))
            }
            _ => Err(WorkspaceBudgetError::new(
                WorkspaceBudgetErrorKind::InvalidPath,
            )),
        }
    }
}

impl Drop for RunningCommand {
    fn drop(&mut self) {
        let idle = {
            let mut state = lock(&self.budget.inner.state);
            let account = state.account(&self.key);
            account.running_commands -= 1;
            account.running_commands == 0
        };
        if idle && let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let budget = self.budget.clone();
            let key = std::mem::take(&mut self.key);
            runtime.spawn_blocking(move || budget.refresh(&key));
        }
    }
}

impl ReplaceReservation {
    /// Reserves space for a file of `new_len` bytes. Can be called again with a larger number.
    pub fn reserve_total(&mut self, new_len: u64) -> Result<(), WorkspaceBudgetError> {
        let additional_growth = new_len
            .saturating_sub(self.old_len)
            .saturating_sub(self.growth);
        let additional_temp = new_len.saturating_sub(self.reserved_temp);
        let mut state = lock(&self.inner.state);
        if additional_growth > 0 {
            let limit = state.namespace_max_bytes;
            let account = state.account(&self.key);
            let charged = account.charge(limit);
            let namespace_total = account
                .used
                .saturating_add(account.reserved)
                .saturating_add(additional_growth);
            if namespace_total > limit {
                return Err(WorkspaceBudgetError::new(if limit < self.inner.max_bytes {
                    WorkspaceBudgetErrorKind::NamespaceCapacity
                } else {
                    WorkspaceBudgetErrorKind::LogicalCapacity
                }));
            }
            if state.charged - u128::from(charged) + u128::from(namespace_total)
                > u128::from(self.inner.max_bytes)
            {
                return Err(WorkspaceBudgetError::new(
                    WorkspaceBudgetErrorKind::LogicalCapacity,
                ));
            }
        }
        if additional_temp > 0 {
            // Both numbers are read under the lock: a write that ends in between would be missing
            // in one of them.
            let available = (self.inner.capacity_probe)(&self.inner.root)
                .map_err(WorkspaceBudgetError::inspect)?;
            if state.unwritten.saturating_add(additional_temp) > available {
                return Err(WorkspaceBudgetError::new(
                    WorkspaceBudgetErrorKind::FilesystemCapacity,
                ));
            }
        }
        state.unwritten += additional_temp;
        state.update(&self.key, |account| account.reserved += additional_growth);
        self.growth += additional_growth;
        self.reserved_temp += additional_temp;
        self.new_len = new_len;
        Ok(())
    }

    /// Tells that `bytes` of the reserved space were written. The file system does not report them
    /// as free any more.
    pub fn written(&mut self, bytes: u64) {
        let bytes = bytes.min(self.reserved_temp - self.written);
        self.written += bytes;
        lock(&self.inner.state).unwritten -= bytes;
    }

    /// Runs `replace`, which moves the new file to the destination, and updates the size of the
    /// namespace. No measurement can see only one of the two. When `replace` fails, the
    /// reservation stays active until it is dropped.
    pub fn commit<E>(&mut self, replace: impl FnOnce() -> Result<(), E>) -> Result<(), E> {
        let files = Arc::clone(&lock(&self.inner.state).account(&self.key).files);
        let _files = lock(&files);
        // If a command has moved the directory, the old file is somewhere else as well. The name of
        // the temporary file exists only once.
        let temporary = self.destination.with_file_name(&self.temporary_name);
        let is_here = fs::symlink_metadata(temporary)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == self.new_len);
        // A command may have changed the old file since `begin_replace`.
        let old_len = regular_file_len(&self.destination);
        replace()?;
        self.release(Some(old_len));
        let mut state = lock(&self.inner.state);
        let account = state.account(&self.key);
        account.stale |= !is_here || account.is_incomplete;
        Ok(())
    }

    pub fn destination(&self) -> &Path {
        &self.destination
    }

    /// The name of the temporary file next to the destination. It must be removed before the
    /// reservation is dropped.
    pub fn temporary_name(&self) -> &OsStr {
        &self.temporary_name
    }

    fn release(&mut self, replaced_len: Option<u64>) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut state = lock(&self.inner.state);
        state.unwritten -= self.reserved_temp - self.written;
        state.update(&self.key, |account| {
            if let Some(old_len) = replaced_len {
                account.used = account
                    .used
                    .saturating_sub(old_len)
                    .saturating_add(self.new_len);
            }
            account.reserved -= self.growth;
            account.replacements.remove(&self.destination);
        });
    }
}

impl Drop for ReplaceReservation {
    fn drop(&mut self) {
        self.release(None);
    }
}

impl fmt::Debug for ReplaceReservation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReplaceReservation")
            .field("destination", &self.destination)
            .field("old_len", &self.old_len)
            .field("new_len", &self.new_len)
            .field("growth", &self.growth)
            .field("active", &self.active)
            .finish()
    }
}

impl fmt::Debug for WorkspaceBudget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WorkspaceBudget")
            .field("root", &self.inner.root)
            .field("max_bytes", &self.inner.max_bytes)
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Entries of the workspace root that belong to the runtime, or to a new ext4 file system, and not
/// to a namespace.
fn is_reserved_entry(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".runtime-") || name == "lost+found"
}

impl WorkspaceBudgetError {
    fn new(kind: WorkspaceBudgetErrorKind) -> Self {
        Self { kind, source: None }
    }

    fn inspect(source: impl ToString) -> Self {
        Self {
            kind: WorkspaceBudgetErrorKind::Inspect,
            source: Some(source.to_string()),
        }
    }
}

impl From<WorkspaceBudgetError> for RuntimeError {
    fn from(error: WorkspaceBudgetError) -> Self {
        let code = match error.kind {
            WorkspaceBudgetErrorKind::InvalidPath => ErrorCode::PathNotAllowed,
            WorkspaceBudgetErrorKind::DestinationBusy | WorkspaceBudgetErrorKind::PathBusy => {
                ErrorCode::DestinationBusy
            }
            WorkspaceBudgetErrorKind::InvalidLimit | WorkspaceBudgetErrorKind::Inspect => {
                ErrorCode::QuotaCheckFailed
            }
            WorkspaceBudgetErrorKind::NamespaceCapacity
            | WorkspaceBudgetErrorKind::LogicalCapacity => ErrorCode::QuotaExceeded,
            WorkspaceBudgetErrorKind::FilesystemCapacity => ErrorCode::DiskFull,
        };
        let message = error.to_string();
        Self {
            source: error.source,
            ..Self::new(code, message)
        }
    }
}

impl fmt::Display for WorkspaceBudgetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self.kind {
            WorkspaceBudgetErrorKind::InvalidLimit => {
                "workspace capacity limit must be greater than zero"
            }
            WorkspaceBudgetErrorKind::InvalidPath => "workspace budget path is outside its root",
            WorkspaceBudgetErrorKind::DestinationBusy => {
                "workspace destination already has an active replacement"
            }
            WorkspaceBudgetErrorKind::PathBusy => "path is in use: a file is being written there",
            WorkspaceBudgetErrorKind::Inspect => "workspace capacity could not be inspected",
            WorkspaceBudgetErrorKind::NamespaceCapacity => {
                "workspace capacity limit of this namespace exceeded"
            }
            WorkspaceBudgetErrorKind::LogicalCapacity => "workspace capacity limit exceeded",
            WorkspaceBudgetErrorKind::FilesystemCapacity => {
                "underlying filesystem capacity is insufficient"
            }
        })
    }
}

impl std::error::Error for WorkspaceBudgetError {}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn available_space(path: &Path) -> io::Result<u64> {
    let stat = rustix::fs::statvfs(path).map_err(io::Error::from)?;
    let unit = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    Ok((stat.f_bavail as u64).saturating_mul(unit))
}

#[cfg(not(unix))]
fn available_space(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "available_space requires Unix",
    ))
}

/// 0 when there is no regular file. The caller finds out about problems with the path when it
/// opens it.
fn regular_file_len(path: &Path) -> u64 {
    fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
        .map_or(0, |metadata| metadata.len())
}

#[cfg(all(test, target_os = "linux"))]
mod tests_size;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};
    use tempfile::tempdir;

    #[test]
    fn concurrent_reservations_do_not_overcommit() {
        let root = tempdir().unwrap();
        let budget = WorkspaceBudget::new(root.path(), 10).unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let first_budget = budget.clone();
        let first_barrier = Arc::clone(&barrier);
        let first = thread::spawn(move || {
            first_barrier.wait();
            first_budget.reserve_replace("first", 7)
        });
        let second_budget = budget.clone();
        let second_barrier = Arc::clone(&barrier);
        let second = thread::spawn(move || {
            second_barrier.wait();
            second_budget.reserve_replace("second", 4)
        });
        barrier.wait();

        let first = first.join().unwrap();
        let second = second.join().unwrap();
        assert_ne!(first.is_ok(), second.is_ok());
        drop(first);
        drop(second);
    }

    #[test]
    fn overlapping_writes_need_one_measurement_after_a_command() {
        let root = tempdir().unwrap();
        let namespace = root.path().join("ns");
        fs::create_dir(&namespace).unwrap();
        let budget = WorkspaceBudget::new(root.path(), 100).unwrap();
        let measurements = || {
            let mut state = lock(&budget.inner.state);
            state.account(OsStr::new("ns")).measurements
        };

        let mut running = budget.reserve_replace("ns/0", 4).unwrap();
        let before = measurements();
        drop(budget.command_started("ns"));
        for index in 0..5 {
            let next = budget
                .reserve_replace(format!("ns/{}", index + 1), 4)
                .unwrap();
            let temporary = namespace.join(running.temporary_name());
            fs::write(&temporary, "text").unwrap();
            let path = namespace.join(index.to_string());
            running.commit(|| fs::rename(temporary, path)).unwrap();
            running = next;
        }

        assert_eq!(measurements(), before + 1);
        assert_eq!(budget.namespace_bytes("ns"), 20);
    }

    #[test]
    fn committed_replacement_counts_for_the_next_one() {
        let root = tempdir().unwrap();
        let budget = WorkspaceBudget::new(root.path(), 10).unwrap();
        let mut first = budget.reserve_replace("first", 6).unwrap();
        first
            .commit(|| fs::write(root.path().join("first"), b"123456"))
            .unwrap();

        let mut second = budget.begin_replace("second").unwrap();
        assert!(second.reserve_total(5).is_err());
    }
}
