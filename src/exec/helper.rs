use super::*;
use crate::sandbox::{SeccompProfile, landlock, namespace};
use anyhow::Context as _;
use std::{convert::Infallible, os::unix::process::CommandExt};

/// Reads the config of a command, builds its sandbox and executes it. Returns only after a
/// failure, which is reported through the status pipe, with the details on stderr.
pub fn exec_from_config_fd(fd: std::os::fd::RawFd) {
    let mut stage = ExecInitStage::StatusCloexec;
    let Err(error) = start_target(fd, &mut stage);
    // First, because the runtime kills this process when it reads the status. Only the runtime
    // reads this output, and it writes it to its log.
    let _ = writeln!(io::stderr(), "agent-runtime-exec: {stage:?}: {error:#}");
    let record = ExecStatusRecord {
        stage,
        errno: errno(&error),
    };
    let _ = status::write_exec_status(EXEC_STATUS_FD, record.encode());
}

fn start_target(
    config_fd: std::os::fd::RawFd,
    stage: &mut ExecInitStage,
) -> anyhow::Result<Infallible> {
    // An executed target closes the status pipe, which tells the runtime that it has started.
    set_descriptor_cloexec(EXEC_STATUS_FD)?;

    *stage = ExecInitStage::ConfigRead;
    let mut payload = read_bounded_exec_spec(config_fd, MAX_EXEC_SPEC_BYTES)?;
    *stage = ExecInitStage::ConfigDecode;
    // The message of serde can quote values of the environment.
    let spec = serde_json::from_slice::<ExecSpec>(&payload)
        .map_err(|error| anyhow::anyhow!("invalid config at column {}", error.column()));
    payload.zeroize();
    let spec = spec?;
    *stage = ExecInitStage::ConfigClose;
    if unsafe { libc::close(config_fd) } != 0 {
        return Err(io::Error::last_os_error().into());
    }

    // Before any other process is created, so that the limits apply to all of them.
    *stage = ExecInitStage::CgroupJoin;
    join_cgroup(&spec.cgroup_procs)?;
    // Before the namespaces: their monitor process stays outside and would keep the descriptors.
    // Before the limits: close_range is complete, whatever the limit for open files is.
    *stage = ExecInitStage::CloseInheritedFds;
    sandbox::close_inherited_fds()?;
    // Before the user namespace. In it, the kernel would count the processes of each command
    // separately, but the limit is meant for all processes of this user together.
    *stage = ExecInitStage::Rlimit;
    apply_rlimits(&spec.rlimits)?;
    if let ExecSandboxSpec::Namespace(ns) = &spec.sandbox {
        *stage = ExecInitStage::NamespaceEnter;
        namespace::enter_namespaces_and_fork(&[EXEC_STATUS_FD, COMMAND_CONTROL_FD])?;
        // Signals to a process group ignore PID namespaces, and the monitor is in this one. Not
        // done by the probe, because the runtime kills a hanging probe by its process group.
        rustix::process::setsid().context("setsid")?;
        // Most commands do not need it. The probe at startup has reported the reason.
        let _ = namespace::enable_loopback();
        *stage = ExecInitStage::MountRoot;
        namespace::setup_pivot_root(ns)?;
    }
    *stage = ExecInitStage::NoNewPrivs;
    sandbox::set_no_new_privs()?;
    let profile = match &spec.sandbox {
        ExecSandboxSpec::Proot { landlock } => {
            *stage = ExecInitStage::Landlock;
            landlock::scope_signals(*landlock)?;
            SeccompProfile::ProotCompat
        }
        ExecSandboxSpec::Namespace(ns) => {
            *stage = ExecInitStage::Landlock;
            landlock::apply_for_namespace(ns.landlock, &ns.readonly_paths)?;
            SeccompProfile::StrictNamespace
        }
    };
    *stage = ExecInitStage::WorkingDirectory;
    std::env::set_current_dir(&spec.cwd)
        .with_context(|| format!("enter {}", spec.cwd.display()))?;
    // Last, because it forbids most of the steps above.
    *stage = ExecInitStage::Seccomp;
    sandbox::apply_untrusted_seccomp_with(profile)?;
    *stage = ExecInitStage::TargetExec;
    status::write_exec_status(EXEC_STATUS_FD, status::EXEC_STATUS_READY)?;
    exec_target(spec)
}

/// The system error behind `error`; 0 if there is none.
fn errno(error: &anyhow::Error) -> u8 {
    error
        .chain()
        .find_map(|cause| {
            let io = cause.downcast_ref::<io::Error>();
            let errno = cause.downcast_ref::<rustix::io::Errno>();
            io.and_then(io::Error::raw_os_error)
                .or(errno.map(|errno| errno.raw_os_error()))
        })
        .and_then(|errno| u8::try_from(errno).ok())
        .unwrap_or(0)
}

fn set_descriptor_cloexec(fd: i32) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let verified = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if verified == -1 {
        return Err(io::Error::last_os_error());
    }
    if verified & libc::FD_CLOEXEC == 0 {
        return Err(io::Error::other("status descriptor is not CLOEXEC"));
    }
    Ok(())
}

fn read_bounded_exec_spec(fd: std::os::fd::RawFd, limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut payload = Vec::new();
    let mut buffer = [0_u8; 4096];
    loop {
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if read == 0 {
            break;
        }
        let read = usize::try_from(read)?;
        if payload.len().saturating_add(read) > limit {
            anyhow::bail!("exec config exceeds {limit} bytes");
        }
        payload.extend_from_slice(&buffer[..read]);
    }
    Ok(payload)
}

fn join_cgroup(cgroup_procs: &Path) -> anyhow::Result<()> {
    if cgroup_procs.file_name().and_then(|name| name.to_str()) != Some("cgroup.procs") {
        anyhow::bail!("exec config cgroup path must end in cgroup.procs");
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(cgroup_procs)
        .and_then(|mut file| write!(file, "{}", std::process::id()))
        .with_context(|| format!("write {}", cgroup_procs.display()))
}

fn apply_rlimits(limits: &RlimitSpec) -> anyhow::Result<()> {
    for (name, resource, value) in [
        ("RLIMIT_NPROC", libc::RLIMIT_NPROC, limits.nproc),
        ("RLIMIT_NOFILE", libc::RLIMIT_NOFILE, limits.nofile),
        ("RLIMIT_FSIZE", libc::RLIMIT_FSIZE, limits.fsize_bytes),
        ("RLIMIT_CORE", libc::RLIMIT_CORE, limits.core_bytes),
    ] {
        let value = libc::rlim_t::try_from(value)?;
        let rlimit = libc::rlimit {
            rlim_cur: value,
            rlim_max: value,
        };
        if unsafe { libc::setrlimit(resource, &rlimit) } != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("set {name} to {value}"));
        }
    }
    Ok(())
}

fn exec_target(spec: ExecSpec) -> anyhow::Result<std::convert::Infallible> {
    validate_environment(&spec.env)?;
    let mut command = std::process::Command::new(&spec.program);
    command.args(&spec.args);
    command.env_clear();
    command.envs(spec.env);
    Err(command.exec()).with_context(|| format!("execute {}", spec.program.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd as _;

    #[test]
    fn helper_bounded_reader_accepts_limit_and_rejects_next_byte() {
        let fixture = tempfile::tempdir().unwrap();
        let payload = fixture.path().join("exec-payload");
        std::fs::write(&payload, vec![b'x'; MAX_EXEC_SPEC_BYTES]).unwrap();
        let input = std::fs::File::open(&payload).unwrap();
        assert_eq!(
            read_bounded_exec_spec(input.as_raw_fd(), MAX_EXEC_SPEC_BYTES)
                .unwrap()
                .len(),
            MAX_EXEC_SPEC_BYTES
        );
        std::fs::write(&payload, vec![b'x'; MAX_EXEC_SPEC_BYTES + 1]).unwrap();
        let input = std::fs::File::open(&payload).unwrap();
        assert!(read_bounded_exec_spec(input.as_raw_fd(), MAX_EXEC_SPEC_BYTES).is_err());
    }

    #[test]
    fn errno_is_found_behind_context() {
        let io = Err::<(), _>(io::Error::from_raw_os_error(libc::EAGAIN)).context("fork");
        assert_eq!(errno(&io.unwrap_err()), libc::EAGAIN as u8);
        let rustix = Err::<(), _>(rustix::io::Errno::NOENT).context("open");
        assert_eq!(errno(&rustix.unwrap_err()), libc::ENOENT as u8);
        assert_eq!(errno(&anyhow::anyhow!("no system error")), 0);
    }
}
