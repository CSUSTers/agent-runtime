use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fmt,
    fs::{self, File},
    io::{self, Read as _, Seek as _, Write as _},
    path::{Path, PathBuf},
    time::Duration,
};

mod parent;

pub use parent::{CgroupMode, ParentLimits};

const COMMAND_PREFIX: &str = "cmd-";
const HASH_COMPONENT_LEN: usize = 20;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const REMOVE_TIMEOUT: Duration = Duration::from_secs(1);
const REQUIRED_CONTROLLERS: [&str; 3] = ["pids", "memory", "cpu"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandLimits {
    pub pids_max: u64,
    pub memory_max_bytes: u64,
    pub memory_swap_max_bytes: u64,
    pub cpu_quota_us: u64,
    pub cpu_period_us: u64,
    pub cpu_budget: Duration,
    pub cleanup_timeout: Duration,
}

impl CommandLimits {
    pub fn approved_defaults() -> Self {
        Self {
            pids_max: 64,
            memory_max_bytes: 256 * 1024 * 1024,
            memory_swap_max_bytes: 0,
            cpu_quota_us: 100_000,
            cpu_period_us: 100_000,
            cpu_budget: Duration::from_secs(120),
            cleanup_timeout: Duration::from_secs(10),
        }
    }

    /// The most CPU time that a command can use before this timeout, on all cores together.
    pub(crate) fn max_cpu_time(&self, timeout: Duration) -> Duration {
        let micros = timeout.as_micros().saturating_mul(self.cpu_quota_us.into())
            / u128::from(self.cpu_period_us);
        Duration::from_micros(u64::try_from(micros).unwrap_or(u64::MAX))
    }

    /// The CPU budget, or `None` if a command with this timeout cannot use it up in time.
    #[cfg(any(test, target_os = "linux"))]
    pub(crate) fn reachable_cpu_budget(&self, timeout: Duration) -> Option<Duration> {
        (self.cpu_budget < self.max_cpu_time(timeout)).then_some(self.cpu_budget)
    }

    fn validate(&self) -> Result<(), CgroupError> {
        if self.pids_max == 0
            || self.memory_max_bytes == 0
            || self.cpu_quota_us == 0
            || self.cpu_period_us == 0
            || self.cpu_budget.is_zero()
            || self.cleanup_timeout.is_zero()
        {
            return Err(CgroupError::new(
                "cgroup limits must be finite and positive except memory.swap.max",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct CgroupConfig {
    pub root: PathBuf,
    pub limits: CommandLimits,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CgroupTopologyConfig {
    pub aggregate_root: PathBuf,
    pub commands_root: PathBuf,
}

impl CgroupTopologyConfig {
    /// Checks that this process and the commands are siblings below the parent, and that the limits
    /// of the parent are high enough for a command with these limits.
    pub fn validate_runtime(
        &self,
        limits: &CommandLimits,
        allow_unlimited: bool,
    ) -> Result<ParentLimits, CgroupError> {
        self.validate(&own_cgroup()?, limits, allow_unlimited)
    }

    pub fn validate(
        &self,
        runtime_cgroup: &Path,
        limits: &CommandLimits,
        allow_unlimited: bool,
    ) -> Result<ParentLimits, CgroupError> {
        let parent = canonical_directory(&self.aggregate_root, "aggregate parent")?;
        let commands = canonical_directory(&self.commands_root, "command cgroup root")?;
        let runtime = canonical_directory(runtime_cgroup, "runtime cgroup")?;
        validate_topology(&parent, &commands, &runtime)?;
        let parent = ParentLimits::read(&parent, allow_unlimited)?;
        parent.check(limits)?;
        Ok(parent)
    }
}

/// The cgroup of this process.
fn own_cgroup() -> Result<PathBuf, CgroupError> {
    let membership = Path::new("/proc/self/cgroup");
    let contents = fs::read_to_string(membership)
        .map_err(|error| CgroupError::io("read runtime cgroup membership", membership, error))?;
    let path = parse_unified_cgroup_path(&contents)?;
    let relative = path.strip_prefix("/").unwrap_or(&path);
    Ok(Path::new("/sys/fs/cgroup").join(relative))
}

pub fn parse_unified_cgroup_path(contents: &str) -> Result<PathBuf, CgroupError> {
    let lines = contents.lines().collect::<Vec<_>>();
    if lines.len() != 1 {
        return Err(CgroupError::new(
            "runtime must have exactly one unified cgroup v2 membership",
        ));
    }
    let Some(path) = lines[0].strip_prefix("0::") else {
        return Err(CgroupError::new(
            "runtime cgroup membership must be a unified 0:: entry",
        ));
    };
    if !path.starts_with('/')
        || path
            .split('/')
            .any(|component| matches!(component, "." | ".."))
    {
        return Err(CgroupError::new(
            "runtime unified cgroup path must be absolute without parent components",
        ));
    }
    Ok(PathBuf::from(path))
}

fn validate_topology(
    aggregate_parent: &Path,
    command_root: &Path,
    runtime_cgroup: &Path,
) -> Result<(), CgroupError> {
    if aggregate_parent == command_root
        || aggregate_parent == runtime_cgroup
        || command_root == runtime_cgroup
        || command_root.parent() != Some(aggregate_parent)
        || runtime_cgroup.parent() != Some(aggregate_parent)
    {
        return Err(CgroupError::new(
            "runtime and command cgroups must be distinct direct children of the approved aggregate parent",
        ));
    }
    validate_controller_file(
        &aggregate_parent.join("cgroup.controllers"),
        "available in the aggregate parent",
    )?;
    validate_controller_file(
        &aggregate_parent.join("cgroup.subtree_control"),
        "enabled in the aggregate parent",
    )?;
    // The kernel moves a process only if the user may write to this file in the closest common
    // parent of both cgroups. Its error does not say which file is meant. A read-only mount does
    // not matter to the kernel: containers often mount only the cgroup of the commands writable.
    let procs = aggregate_parent.join("cgroup.procs");
    match fs::OpenOptions::new().write(true).open(&procs) {
        Err(error) if error.kind() != io::ErrorKind::ReadOnlyFilesystem => Err(CgroupError::io(
            "open writable cgroup control",
            &procs,
            error,
        )),
        _ => Ok(()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandIdentity {
    pub namespace_hash: String,
    pub run_id_hash: String,
    pub command_id: String,
}

impl CommandIdentity {
    pub fn new(namespace: &str, run_id: &str, command_id: &str) -> Self {
        Self {
            namespace_hash: hash_component(namespace),
            run_id_hash: hash_component(run_id),
            command_id: hash_component(command_id),
        }
    }

    pub fn cgroup_name(&self) -> String {
        format!(
            "{COMMAND_PREFIX}{}-{}-{}",
            self.namespace_hash, self.run_id_hash, self.command_id
        )
    }
}

#[derive(Debug)]
pub struct CgroupError {
    message: String,
    source: Option<io::Error>,
}

impl CgroupError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            source: None,
        }
    }

    fn io(operation: &str, path: &Path, error: io::Error) -> Self {
        Self {
            message: format!("{operation} {}: {error}", path.display()),
            source: Some(error),
        }
    }

    pub fn io_error(&self) -> Option<&io::Error> {
        self.source.as_ref()
    }
}

impl fmt::Display for CgroupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}
impl std::error::Error for CgroupError {}

#[derive(Clone, Debug)]
pub struct CgroupManager {
    root: PathBuf,
    limits: CommandLimits,
    #[cfg(test)]
    fixture: bool,
    #[cfg(test)]
    fixture_kill_log: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
}

impl CgroupManager {
    pub fn validate(root: impl AsRef<Path>, limits: CommandLimits) -> Result<Self, CgroupError> {
        Self::validate_inner(root.as_ref(), limits, false)
    }

    fn validate_inner(
        root: &Path,
        limits: CommandLimits,
        #[allow(unused_variables)] fixture: bool,
    ) -> Result<Self, CgroupError> {
        limits.validate()?;
        let root = canonical_directory(root, "command cgroup root")?;
        validate_controller_file(&root.join("cgroup.controllers"), "available")?;
        validate_controller_file(&root.join("cgroup.subtree_control"), "enabled")?;
        // Only the existence is checked: this file stays owned by root when systemd delegates a
        // subtree, while the files of the command cgroups belong to the runtime.
        let kill = root.join("cgroup.kill");
        fs::metadata(&kill).map_err(|error| {
            CgroupError::io(
                "command cgroups need cgroup.kill (Linux 5.14 or newer)",
                &kill,
                error,
            )
        })?;
        Ok(Self {
            root,
            limits,
            #[cfg(test)]
            fixture,
            #[cfg(test)]
            fixture_kill_log: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        })
    }

    #[cfg(test)]
    pub(crate) fn validate_fixture(
        root: impl AsRef<Path>,
        limits: CommandLimits,
    ) -> Result<Self, CgroupError> {
        Self::validate_inner(root.as_ref(), limits, true)
    }

    pub fn limits(&self) -> &CommandLimits {
        &self.limits
    }

    /// Removes the command cgroups of an earlier run. Tries all of them and reports the first
    /// failure.
    pub async fn recover_stale(&self) -> Result<(), CgroupError> {
        let entries = fs::read_dir(&self.root)
            .map_err(|error| CgroupError::io("read cgroup root", &self.root, error))?;
        let mut result = Ok(());
        for entry in entries {
            let entry =
                entry.map_err(|error| CgroupError::io("read cgroup entry", &self.root, error))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry
                .file_type()
                .map_err(|error| CgroupError::io("inspect cgroup entry", &entry.path(), error))?
                .is_dir();
            if is_dir && name.starts_with(COMMAND_PREFIX) {
                let removed = match self.open(entry.path(), name) {
                    Ok(group) => match group.kill_and_wait().await {
                        Ok(()) => group.remove().await,
                        Err(error) => Err(error),
                    },
                    Err(error) => Err(error),
                };
                result = result.and(removed);
            }
        }
        result
    }

    pub fn create(&self, id: &CommandIdentity) -> Result<CommandCgroup, CgroupError> {
        let name = id.cgroup_name();
        let path = self.root.join(&name);
        fs::create_dir(&path)
            .map_err(|error| CgroupError::io("create command cgroup", &path, error))?;
        let result = (|| {
            #[cfg(test)]
            if self.fixture {
                for (file, content) in [
                    ("cgroup.procs", ""),
                    ("cgroup.events", "populated 0\n"),
                    ("cgroup.kill", ""),
                    ("cpu.stat", "usage_usec 0\n"),
                    ("memory.events", "oom_kill 0\n"),
                ] {
                    write_control(&path, file, content)?;
                }
            }
            write_control(&path, "pids.max", self.limits.pids_max.to_string())?;
            write_control(
                &path,
                "memory.max",
                self.limits.memory_max_bytes.to_string(),
            )?;
            write_control(
                &path,
                "memory.swap.max",
                self.limits.memory_swap_max_bytes.to_string(),
            )?;
            write_control(&path, "memory.oom.group", "1")?;
            write_control(
                &path,
                "cpu.max",
                format!("{} {}", self.limits.cpu_quota_us, self.limits.cpu_period_us),
            )?;
            self.open(path.clone(), name)
        })();
        result.map_err(|mut error| {
            if let Err(cleanup_error) = self.remove_new(&path) {
                error.message.push_str(&format!(
                    "; remove partially created command cgroup: {cleanup_error}"
                ));
            }
            error
        })
    }

    fn open(&self, path: PathBuf, name: String) -> Result<CommandCgroup, CgroupError> {
        let open = |file: &str, write: bool| {
            let file = path.join(file);
            fs::OpenOptions::new()
                .read(!write)
                .write(write)
                .open(&file)
                .map_err(|error| CgroupError::io("open cgroup control", &file, error))
        };
        Ok(CommandCgroup {
            kill: open("cgroup.kill", true)?,
            events: open("cgroup.events", false)?,
            cpu_stat: open("cpu.stat", false)?,
            procs_path: path.join("cgroup.procs"),
            path,
            name,
            cleanup_timeout: self.limits.cleanup_timeout,
            #[cfg(test)]
            fixture: self.fixture,
            #[cfg(test)]
            fixture_kill_log: self.fixture_kill_log.clone(),
        })
    }

    fn remove_new(&self, path: &Path) -> io::Result<()> {
        #[cfg(test)]
        if self.fixture {
            return fs::remove_dir_all(path);
        }
        fs::remove_dir(path)
    }
    #[cfg(test)]
    pub(crate) fn fixture_kill_log(&self) -> Vec<PathBuf> {
        self.fixture_kill_log.lock().unwrap().clone()
    }
}

/// The control files that end a command are opened when its cgroup is created, so that a command
/// can also be killed while the runtime has no file descriptor left.
#[derive(Debug)]
pub struct CommandCgroup {
    path: PathBuf,
    procs_path: PathBuf,
    name: String,
    cleanup_timeout: Duration,
    kill: File,
    events: File,
    cpu_stat: File,
    #[cfg(test)]
    fixture: bool,
    #[cfg(test)]
    fixture_kill_log: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
}

impl CommandCgroup {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn procs_path(&self) -> &Path {
        &self.procs_path
    }

    pub fn cpu_usage(&self) -> Result<Duration, CgroupError> {
        let path = self.path.join("cpu.stat");
        let contents = read_again(&self.cpu_stat)
            .map_err(|error| CgroupError::io("read cpu.stat", &path, error))?;
        find_value(&contents, "usage_usec")
            .map(Duration::from_micros)
            .ok_or_else(|| CgroupError::new(format!("invalid cpu.stat at {}", path.display())))
    }

    /// Whether the kernel killed a process of this cgroup because there was no memory left.
    pub fn out_of_memory(&self) -> Result<bool, CgroupError> {
        let path = self.path.join("memory.events");
        let contents = fs::read_to_string(&path)
            .map_err(|error| CgroupError::io("read memory.events", &path, error))?;
        // Not `oom`, which does not count when the limit of a parent was reached.
        find_value(&contents, "oom_kill")
            .map(|kills| kills > 0)
            .ok_or_else(|| CgroupError::new(format!("invalid {}", path.display())))
    }

    /// Kills all processes in the cgroup and waits until they are gone. An error means that some
    /// of them may still run.
    pub async fn kill_and_wait(&self) -> Result<(), CgroupError> {
        #[cfg(test)]
        if self.fixture {
            self.fixture_kill_log
                .lock()
                .unwrap()
                .push(self.path.clone());
        }
        let deadline = tokio::time::Instant::now() + self.cleanup_timeout;
        loop {
            let error = match self.kill_and_check() {
                Ok(false) => return Ok(()),
                Ok(true) => CgroupError::new(format!(
                    "timed out waiting for cgroup {} to become empty",
                    self.path.display()
                )),
                Err(error) => {
                    // Somebody else already removed the cgroup, so it was empty.
                    if !self.path.exists() {
                        return Ok(());
                    }
                    error
                }
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(error);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    fn kill_and_check(&self) -> Result<bool, CgroupError> {
        (&self.kill)
            .write_all(b"1")
            .map_err(|error| CgroupError::io("kill cgroup", &self.path, error))?;
        let contents = read_again(&self.events)
            .map_err(|error| CgroupError::io("read cgroup.events of", &self.path, error))?;
        match find_value(&contents, "populated") {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(CgroupError::new(format!(
                "invalid cgroup.events at {}",
                self.path.display()
            ))),
        }
    }

    /// Removes the cgroup after `kill_and_wait`.
    pub async fn remove(&self) -> Result<(), CgroupError> {
        let deadline = tokio::time::Instant::now() + REMOVE_TIMEOUT;
        loop {
            #[cfg(test)]
            let removed = if self.fixture {
                fs::remove_dir_all(&self.path)
            } else {
                fs::remove_dir(&self.path)
            };
            #[cfg(not(test))]
            let removed = fs::remove_dir(&self.path);
            match removed {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error)
                    if error.kind() == io::ErrorKind::ResourceBusy
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(POLL_INTERVAL).await;
                }
                Err(error) => {
                    return Err(CgroupError::io("remove command cgroup", &self.path, error));
                }
            }
        }
    }
}

/// Reads an open cgroup file from the start; the kernel then produces its current content.
fn read_again(mut file: &File) -> io::Result<String> {
    let mut contents = String::new();
    file.rewind()?;
    file.read_to_string(&mut contents)?;
    Ok(contents)
}

fn find_value(contents: &str, key: &str) -> Option<u64> {
    contents.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        match (fields.next(), fields.next(), fields.next()) {
            (Some(name), Some(value), None) if name == key => value.parse().ok(),
            _ => None,
        }
    })
}
fn hash_component(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let encoded = crate::hex_string(&digest);
    encoded[..HASH_COMPONENT_LEN].to_string()
}

fn canonical_directory(path: &Path, description: &str) -> Result<PathBuf, CgroupError> {
    let canonical = fs::canonicalize(path)
        .map_err(|error| CgroupError::io(&format!("open {description}"), path, error))?;
    let metadata = fs::metadata(&canonical)
        .map_err(|error| CgroupError::io(&format!("inspect {description}"), &canonical, error))?;
    if !metadata.is_dir() {
        return Err(CgroupError::new(format!(
            "{description} {} is not a directory",
            canonical.display()
        )));
    }
    Ok(canonical)
}

fn validate_controller_file(path: &Path, state: &str) -> Result<(), CgroupError> {
    let contents = fs::read_to_string(path)
        .map_err(|error| CgroupError::io("read cgroup controller file", path, error))?;
    let controllers: BTreeSet<_> = contents
        .split_whitespace()
        .map(|controller| controller.trim_start_matches('+'))
        .collect();
    for required in REQUIRED_CONTROLLERS {
        if !controllers.contains(required) {
            return Err(CgroupError::new(format!(
                "required cgroup controller {required} is not {state} in {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn write_control(directory: &Path, name: &str, value: impl AsRef<[u8]>) -> Result<(), CgroupError> {
    let path = directory.join(name);
    fs::write(&path, value).map_err(|error| CgroupError::io("write cgroup control", &path, error))
}

#[cfg(test)]
mod tests {
    use super::{CgroupManager, CommandIdentity, CommandLimits};
    use std::{fs, time::Duration};
    use tempfile::tempdir;

    fn fake_root(controllers: &str) -> tempfile::TempDir {
        let root = tempdir().unwrap();
        fs::write(root.path().join("cgroup.controllers"), controllers).unwrap();
        fs::write(root.path().join("cgroup.subtree_control"), controllers).unwrap();
        fs::write(root.path().join("cgroup.procs"), "").unwrap();
        fs::write(root.path().join("cgroup.kill"), "").unwrap();
        root
    }

    #[test]
    fn command_defaults_write_the_approved_limits() {
        let root = fake_root("pids memory cpu");
        let manager =
            CgroupManager::validate_fixture(root.path(), CommandLimits::approved_defaults())
                .unwrap();
        let group = manager
            .create(&CommandIdentity::new("namespace", "run", "command"))
            .unwrap();

        assert_eq!(
            fs::read_to_string(group.path().join("pids.max")).unwrap(),
            "64"
        );
        assert_eq!(
            fs::read_to_string(group.path().join("memory.max")).unwrap(),
            "268435456"
        );
        assert_eq!(
            fs::read_to_string(group.path().join("memory.swap.max")).unwrap(),
            "0"
        );
        assert_eq!(
            fs::read_to_string(group.path().join("memory.oom.group")).unwrap(),
            "1"
        );
        assert_eq!(
            fs::read_to_string(group.path().join("cpu.max")).unwrap(),
            "100000 100000"
        );
    }

    #[test]
    fn validation_rejects_missing_controller() {
        let missing = fake_root("pids memory");
        let error =
            CgroupManager::validate_fixture(missing.path(), CommandLimits::approved_defaults())
                .unwrap_err();
        assert!(error.to_string().contains("cpu"));
    }

    #[test]
    fn validation_rejects_a_kernel_without_cgroup_kill() {
        let root = fake_root("pids memory cpu");
        fs::remove_file(root.path().join("cgroup.kill")).unwrap();
        let error =
            CgroupManager::validate_fixture(root.path(), CommandLimits::approved_defaults())
                .unwrap_err();
        assert!(error.to_string().contains("Linux 5.14"), "{error}");
    }

    #[test]
    fn cpu_budget_is_only_checked_if_it_can_end_the_command() {
        let mut limits = CommandLimits::approved_defaults();
        limits.cpu_budget = Duration::from_secs(10);
        assert_eq!(limits.reachable_cpu_budget(Duration::from_secs(10)), None);
        assert_eq!(
            limits.reachable_cpu_budget(Duration::from_secs(11)),
            Some(Duration::from_secs(10))
        );
        limits.cpu_quota_us = limits.cpu_period_us * 2;
        assert!(
            limits
                .reachable_cpu_budget(Duration::from_secs(6))
                .is_some()
        );
        limits.cpu_quota_us = limits.cpu_period_us / 2;
        assert_eq!(limits.reachable_cpu_budget(Duration::from_secs(20)), None);
    }

    #[tokio::test]
    async fn stale_recovery_kills_waits_for_empty_and_removes_groups() {
        let root = fake_root("pids memory cpu");
        let stale = root.path().join("cmd-stale");
        fs::create_dir(&stale).unwrap();
        fs::write(stale.join("cgroup.kill"), "0").unwrap();
        fs::write(stale.join("cgroup.events"), "populated 0\n").unwrap();
        fs::write(stale.join("cpu.stat"), "").unwrap();
        let expected_stale = fs::canonicalize(&stale).unwrap();
        let manager =
            CgroupManager::validate_fixture(root.path(), CommandLimits::approved_defaults())
                .unwrap();

        manager.recover_stale().await.unwrap();

        assert!(!stale.exists());
        assert_eq!(manager.fixture_kill_log(), [expected_stale]);
    }

    #[test]
    fn identities_are_fixed_length_hash_safe_components() {
        let identity = CommandIdentity::new("../namespace", "run/../../id", "command with spaces");
        for component in [
            &identity.namespace_hash,
            &identity.run_id_hash,
            &identity.command_id,
        ] {
            assert_eq!(component.len(), 20);
            assert!(component.bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn cpu_usage_parses_usage_usec_exactly() {
        let root = fake_root("pids memory cpu");
        let manager =
            CgroupManager::validate_fixture(root.path(), CommandLimits::approved_defaults())
                .unwrap();
        let group = manager
            .create(&CommandIdentity::new("namespace", "run", "cpu"))
            .unwrap();
        fs::write(group.path().join("cpu.stat"), "usage_usec 123456\n").unwrap();

        assert_eq!(group.cpu_usage().unwrap(), Duration::from_micros(123_456));
    }

    #[test]
    fn invalid_cpu_stat_is_an_error() {
        let root = fake_root("pids memory cpu");
        let manager =
            CgroupManager::validate_fixture(root.path(), CommandLimits::approved_defaults())
                .unwrap();
        let group = manager
            .create(&CommandIdentity::new("namespace", "run", "cpu"))
            .unwrap();

        fs::write(group.path().join("cpu.stat"), "usage_usec invalid\n").unwrap();
        assert!(group.cpu_usage().is_err());
    }

    #[tokio::test]
    async fn command_cleanup_writes_kill_waits_for_populated_zero_and_removes() {
        let root = fake_root("pids memory cpu");
        let manager =
            CgroupManager::validate_fixture(root.path(), CommandLimits::approved_defaults())
                .unwrap();
        let group = manager
            .create(&CommandIdentity::new("namespace", "run", "cleanup"))
            .unwrap();
        let path = group.path().to_path_buf();

        group.kill_and_wait().await.unwrap();
        assert_eq!(fs::read_to_string(path.join("cgroup.kill")).unwrap(), "1");
        for _ in 0..2 {
            group.remove().await.unwrap();
            assert!(!path.exists());
        }
    }

    #[tokio::test]
    async fn command_cleanup_propagates_populated_timeout() {
        let root = fake_root("pids memory cpu");
        let mut limits = CommandLimits::approved_defaults();
        limits.cleanup_timeout = Duration::from_millis(20);
        let manager = CgroupManager::validate_fixture(root.path(), limits).unwrap();
        let group = manager
            .create(&CommandIdentity::new("namespace", "run", "stuck"))
            .unwrap();
        fs::write(group.path().join("cgroup.events"), "populated 1\n").unwrap();

        let error = group.kill_and_wait().await.unwrap_err();

        assert!(error.to_string().contains("timed out waiting for cgroup"));
    }
}
