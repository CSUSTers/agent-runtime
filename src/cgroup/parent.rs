//! The parent cgroup, which contains the runtime and all commands. Its limits protect the host.

use super::{
    CgroupError, CgroupTopologyConfig, CommandLimits, REQUIRED_CONTROLLERS, own_cgroup,
    write_control,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{Duration, Instant},
};

/// What the commands leave for the runtime itself.
const RUNTIME_PIDS: u64 = 32;
const RUNTIME_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CONCURRENT_COMMANDS: u64 = 1024;
const ESRCH: i32 = 3;
const MOVE_TIMEOUT: Duration = Duration::from_secs(5);

/// Who creates the cgroups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CgroupMode {
    /// They exist, and the runtime only checks them.
    External(CgroupTopologyConfig),
    /// The runtime divides the cgroup that it was started in, and moves all processes that it finds
    /// there.
    Delegated,
}

impl CgroupMode {
    /// Returns the directory for the cgroups of the commands and the limits of the parent. Without
    /// `allow_unlimited`, a parent without limits is an error. The commands leave `output_bytes`
    /// for the output of ended execs, unless a single command needs that memory. Can be repeated
    /// after a failure.
    pub fn prepare(
        &self,
        limits: &CommandLimits,
        allow_unlimited: bool,
        output_bytes: u64,
    ) -> Result<(PathBuf, ParentLimits), CgroupError> {
        match self {
            Self::External(topology) => {
                let mut parent = topology.validate_runtime(limits, allow_unlimited)?;
                parent.output_bytes = output_bytes;
                Ok((topology.commands_root.clone(), parent))
            }
            Self::Delegated => {
                // Dividing it moves this process to a child, which must not be divided again.
                static STARTED_IN: OnceLock<PathBuf> = OnceLock::new();
                let own = own_cgroup()?;
                let topology = divide(STARTED_IN.get_or_init(|| own).clone())?;
                let mut parent = topology.validate_runtime(limits, allow_unlimited)?;
                parent.output_bytes = output_bytes;
                parent.limit_commands(&topology.commands_root, limits)?;
                Ok((topology.commands_root, parent))
            }
        }
    }
}

/// Moves all processes of `parent` to a new child cgroup, because the kernel only allows
/// controllers for the children of a cgroup that has no processes itself.
fn divide(parent: PathBuf) -> Result<CgroupTopologyConfig, CgroupError> {
    let service = parent.join("service");
    let commands_root = parent.join("commands");
    for path in [&service, &commands_root] {
        match fs::create_dir(path) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                return Err(CgroupError::io("create cgroup", path, error));
            }
            _ => {}
        }
    }
    let controllers = REQUIRED_CONTROLLERS
        .map(|name| format!("+{name}"))
        .join(" ");
    let deadline = Instant::now() + MOVE_TIMEOUT;
    loop {
        move_processes(&parent, &service)?;
        match write_control(&parent, "cgroup.subtree_control", &controllers) {
            Ok(()) => break,
            // A process has been created in the meantime.
            Err(error)
                if error.io_error().map(io::Error::kind) == Some(io::ErrorKind::ResourceBusy)
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
    write_control(&commands_root, "cgroup.subtree_control", &controllers)?;
    Ok(CgroupTopologyConfig {
        aggregate_root: parent,
        commands_root,
    })
}

fn move_processes(from: &Path, to: &Path) -> Result<(), CgroupError> {
    let source = from.join("cgroup.procs");
    let processes = fs::read_to_string(&source)
        .map_err(|error| CgroupError::io("read cgroup.procs", &source, error))?;
    for pid in processes.lines() {
        let target = to.join("cgroup.procs");
        match fs::write(&target, pid) {
            // The process has ended.
            Err(error) if error.raw_os_error() == Some(ESRCH) => {}
            Err(error) => {
                let operation = format!("move process {pid} to");
                return Err(CgroupError::io(&operation, &target, error));
            }
            Ok(()) => {}
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParentLimits {
    parent: PathBuf,
    pids: u64,
    memory_bytes: u64,
    swap_bytes: u64,
    cpu_quota_us: u64,
    cpu_period_us: u64,
    /// What the runtime needs in addition for the output of ended execs.
    output_bytes: u64,
}

impl ParentLimits {
    /// With `allow_unlimited`, the size of the machine takes the place of a missing limit.
    pub(super) fn read(parent: &Path, allow_unlimited: bool) -> Result<Self, CgroupError> {
        let read = |file: &str| {
            let path = parent.join(file);
            fs::read_to_string(&path)
                .map_err(|error| CgroupError::io("read limit of the parent cgroup", &path, error))
        };
        let invalid =
            |file: &str| CgroupError::new(format!("{} is invalid", parent.join(file).display()));
        let limit = |file: &str, value: &str, machine: Option<u64>| match value.trim() {
            "max" if allow_unlimited => Ok(machine.unwrap_or(u64::MAX)),
            "max" => Err(CgroupError::new(format!(
                "{} is max, but the parent cgroup must have a limit that protects the host, unless AGENT_RUNTIME_CGROUP_ALLOW_UNLIMITED_PARENT is true",
                parent.join(file).display()
            ))),
            value => value.parse::<u64>().map_err(|_| invalid(file)),
        };
        let cpu = read("cpu.max")?;
        let (quota, period) = cpu
            .trim()
            .split_once(' ')
            .ok_or_else(|| invalid("cpu.max"))?;
        let cpu_period_us = period.parse::<u64>().map_err(|_| invalid("cpu.max"))?;
        let cores = std::thread::available_parallelism().map_or(1, |cores| cores.get() as u64);
        Ok(Self {
            parent: parent.to_path_buf(),
            pids: limit("pids.max", &read("pids.max")?, machine_pids())?,
            memory_bytes: limit("memory.max", &read("memory.max")?, machine_memory())?,
            swap_bytes: limit("memory.swap.max", &read("memory.swap.max")?, None)?,
            cpu_quota_us: limit("cpu.max", quota, Some(cores * cpu_period_us))?,
            cpu_period_us,
            output_bytes: 0,
        })
    }

    /// Whether one command can use all that it may use.
    pub(super) fn check(&self, limits: &CommandLimits) -> Result<(), CgroupError> {
        for (file, actual, name, wanted, reserve) in [
            (
                "pids.max",
                self.pids,
                "AGENT_RUNTIME_COMMAND_PIDS_MAX",
                limits.pids_max,
                RUNTIME_PIDS,
            ),
            (
                "memory.max",
                self.memory_bytes,
                "AGENT_RUNTIME_COMMAND_MEMORY_MAX_BYTES",
                limits.memory_max_bytes,
                RUNTIME_MEMORY_BYTES,
            ),
            (
                "memory.swap.max",
                self.swap_bytes,
                "AGENT_RUNTIME_COMMAND_MEMORY_SWAP_MAX_BYTES",
                limits.memory_swap_max_bytes,
                0,
            ),
        ] {
            let needed = wanted.saturating_add(reserve);
            if actual < needed {
                return Err(CgroupError::new(format!(
                    "{} is {actual}, but must be at least {needed}: {wanted} for {name} and {reserve} for the runtime",
                    self.parent.join(file).display()
                )));
            }
        }
        let needed = (u128::from(limits.cpu_quota_us) * u128::from(self.cpu_period_us))
            .div_ceil(limits.cpu_period_us.into());
        if u128::from(self.cpu_quota_us) < needed {
            return Err(CgroupError::new(format!(
                "{} is {} {period}, but must be at least {needed} {period} for AGENT_RUNTIME_COMMAND_CPU_QUOTA_US={}",
                self.parent.join("cpu.max").display(),
                self.cpu_quota_us,
                limits.cpu_quota_us,
                period = self.cpu_period_us,
            )));
        }
        Ok(())
    }

    /// Keeps the reserve of the runtime free, however many commands run.
    fn limit_commands(
        &self,
        commands_root: &Path,
        limits: &CommandLimits,
    ) -> Result<(), CgroupError> {
        let memory = self.command_memory(limits);
        write_control(commands_root, "pids.max", self.command_pids().to_string())?;
        write_control(commands_root, "memory.max", memory.to_string())
    }

    /// How many processes all commands together may have.
    pub fn command_pids(&self) -> u64 {
        self.pids - RUNTIME_PIDS
    }

    fn command_memory(&self, limits: &CommandLimits) -> u64 {
        (self.memory_bytes - RUNTIME_MEMORY_BYTES)
            .saturating_sub(self.output_bytes)
            .max(limits.memory_max_bytes)
    }

    /// How many commands can use all of their processes and memory at the same time.
    pub fn max_concurrent_commands(&self, limits: &CommandLimits) -> u64 {
        let by_pids = self.command_pids() / limits.pids_max;
        let by_memory = self.command_memory(limits) / limits.memory_max_bytes;
        by_pids.min(by_memory).clamp(1, MAX_CONCURRENT_COMMANDS)
    }
}

fn machine_pids() -> Option<u64> {
    let pid_max = fs::read_to_string("/proc/sys/kernel/pid_max").ok()?;
    pid_max.trim().parse().ok()
}

fn machine_memory() -> Option<u64> {
    let contents = fs::read_to_string("/proc/meminfo").ok()?;
    let total = contents
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib = total
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(kib * 1024)
}
