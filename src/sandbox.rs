#[cfg(target_os = "linux")]
use crate::exec::{COMMAND_CONTROL_FD, EXEC_STATUS_FD};
#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, io};

#[cfg(target_os = "linux")]
pub mod landlock;
#[cfg(target_os = "linux")]
pub mod namespace;

/// What commands see of /etc, as far as the host has it. The rest can contain secrets.
/// `AGENT_RUNTIME_SANDBOX_READONLY_PATHS` adds more.
pub(crate) const ETC_PATHS: [&str; 36] = [
    // Shell
    "bash.bashrc",
    "bashrc",
    "inputrc",
    "profile",
    "profile.d",
    "shells",
    // Libraries and commands
    "alternatives",
    "ld.so.cache",
    "ld.so.conf",
    "ld.so.conf.d",
    // Names
    "group",
    "host.conf",
    "hosts",
    "nsswitch.conf",
    "passwd",
    "protocols",
    "services",
    // Time and language
    "locale.alias",
    "locale.conf",
    "localtime",
    "timezone",
    // Certificates and TLS, but no private keys
    "ca-certificates",
    "crypto-policies",
    "pki/ca-trust",
    "pki/tls/cert.pem",
    "pki/tls/certs",
    "pki/tls/openssl.cnf",
    "ssl/cert.pem",
    "ssl/certs",
    "ssl/openssl.cnf",
    // Others
    "debian_version",
    "fonts",
    "lsb-release",
    "mime.types",
    "os-release",
    "terminfo",
];

pub fn harden_runtime_supervisor() -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(anyhow::anyhow!(
            "set runtime supervisor non-dumpable: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

pub fn runtime_supervisor_dumpable() -> anyhow::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        let value = unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) };
        if value < 0 {
            return Err(anyhow::anyhow!(
                "read runtime supervisor dumpable status: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(value != 0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(false)
    }
}

#[cfg(target_os = "linux")]
fn close_range(first: u32, last: u32) -> io::Result<()> {
    if unsafe { libc::syscall(libc::SYS_close_range, first, last, 0_u32) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Fails if the kernel or a seccomp filter does not allow `close_range`.
#[cfg(target_os = "linux")]
pub(crate) fn check_close_range() -> io::Result<()> {
    // No descriptor has this number, so nothing is closed.
    close_range(u32::MAX, u32::MAX)
}

/// Closes all descriptors except the standard streams, the command control and the exec status.
#[cfg(target_os = "linux")]
pub(crate) fn close_inherited_fds() -> io::Result<()> {
    const _: () = assert!(COMMAND_CONTROL_FD == 4 && EXEC_STATUS_FD == 5);
    close_range(3, 3)?;
    close_range(6, u32::MAX)
}

#[cfg(target_os = "linux")]
pub(crate) fn set_no_new_privs() -> anyhow::Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SeccompProfile {
    /// Commands share the network, the processes and the user with the runtime.
    ProotCompat,
    /// Every command has its own namespaces.
    StrictNamespace,
}

#[cfg(target_os = "linux")]
pub fn apply_untrusted_seccomp_with(profile: SeccompProfile) -> anyhow::Result<()> {
    let filters = build_untrusted_seccomp(profile)?;
    apply_untrusted_seccomp_filters(&filters)
}

#[cfg(target_os = "linux")]
pub(crate) struct UntrustedSeccomp {
    /// Programs use older system calls instead of these.
    missing: seccompiler::BpfProgram,
    full: seccompiler::BpfProgram,
    /// These succeed without an effect.
    ignored: seccompiler::BpfProgram,
}

#[cfg(target_os = "linux")]
pub(crate) fn build_untrusted_seccomp(profile: SeccompProfile) -> anyhow::Result<UntrustedSeccomp> {
    let mut missing = seccompiler::BpfProgram::new();
    #[cfg(target_arch = "x86_64")]
    missing.extend(x32_is_missing());
    missing.extend(seccomp_filter(
        missing_seccomp_rules(profile),
        seccompiler::SeccompAction::Errno(libc::ENOSYS as u32),
    )?);
    Ok(UntrustedSeccomp {
        missing,
        full: seccomp_filter(
            untrusted_seccomp_rules(profile)?,
            seccompiler::SeccompAction::Errno(libc::EPERM as u32),
        )?,
        ignored: seccomp_filter(
            ignored_seccomp_rules()?,
            seccompiler::SeccompAction::Errno(0),
        )?,
    })
}

/// The start of a filter that refuses the x32 ABI, which has its own number for every system call.
/// Hardly any program uses it, and many kernels do not have it either.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn x32_is_missing() -> [seccompiler::sock_filter; 3] {
    use libc::{BPF_ABS, BPF_JGE, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W, SECCOMP_RET_ERRNO};

    const FIRST_X32_NUMBER: u32 = 0x4000_0000;
    // `skip` is the number of steps to leave out if a condition is false.
    let step = |code: u32, k, skip| seccompiler::sock_filter {
        code: code as u16,
        jt: 0,
        jf: skip,
        k,
    };
    [
        // The number is at the start of the data that a filter sees.
        step(BPF_LD | BPF_W | BPF_ABS, 0, 0),
        step(BPF_JMP | BPF_JGE | BPF_K, FIRST_X32_NUMBER, 1),
        step(BPF_RET | BPF_K, SECCOMP_RET_ERRNO | libc::ENOSYS as u32, 0),
    ]
}

#[cfg(target_os = "linux")]
pub(crate) fn apply_untrusted_seccomp_filters(filters: &UntrustedSeccomp) -> anyhow::Result<()> {
    seccompiler::apply_filter(&filters.missing)
        .map_err(|error| anyhow::anyhow!("apply seccomp for missing system calls: {error}"))?;
    seccompiler::apply_filter(&filters.ignored)
        .map_err(|error| anyhow::anyhow!("apply seccomp for ignored system calls: {error}"))?;
    seccompiler::apply_filter(&filters.full)
        .map_err(|error| anyhow::anyhow!("apply untrusted command seccomp: {error}"))
}

#[cfg(target_os = "linux")]
fn seccomp_filter(
    rules: BTreeMap<i64, Vec<seccompiler::SeccompRule>>,
    match_action: seccompiler::SeccompAction,
) -> anyhow::Result<seccompiler::BpfProgram> {
    use seccompiler::{SeccompAction, SeccompFilter, TargetArch};

    let target_arch = match std::env::consts::ARCH {
        "x86_64" => TargetArch::x86_64,
        "aarch64" => TargetArch::aarch64,
        arch => anyhow::bail!("command seccomp is unsupported on Linux architecture {arch}"),
    };
    let filter = SeccompFilter::new(rules, SeccompAction::Allow, match_action, target_arch)?;
    filter.try_into().map_err(Into::into)
}

#[cfg(target_os = "linux")]
fn untrusted_seccomp_rules(
    profile: SeccompProfile,
) -> anyhow::Result<BTreeMap<i64, Vec<seccompiler::SeccompRule>>> {
    use seccompiler::{SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompRule};

    let socket_families: &[i32] = match profile {
        SeccompProfile::ProotCompat => &[libc::AF_UNIX],
        // The network namespace has only the loopback interface.
        SeccompProfile::StrictNamespace => &[libc::AF_UNIX, libc::AF_INET, libc::AF_INET6],
    };
    // One rule, because a call is denied if any rule matches with all of its conditions.
    let socket_rule = SeccompRule::new(
        socket_families
            .iter()
            .map(|family| {
                SeccompCondition::new(0, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, *family as u64)
            })
            .collect::<Result<_, _>>()?,
    )?;
    let clone_rules = [
        libc::CLONE_NEWCGROUP,
        libc::CLONE_NEWIPC,
        libc::CLONE_NEWNET,
        libc::CLONE_NEWNS,
        libc::CLONE_NEWPID,
        libc::CLONE_NEWTIME,
        libc::CLONE_NEWUSER,
        libc::CLONE_NEWUTS,
    ]
    .into_iter()
    .map(|flag| {
        Ok(SeccompRule::new(vec![SeccompCondition::new(
            0,
            SeccompCmpArgLen::Qword,
            SeccompCmpOp::MaskedEq(flag as u64),
            flag as u64,
        )?])?)
    })
    .collect::<anyhow::Result<Vec<_>>>()?;

    let nonpositive_pid_rules = |arg: u8| -> anyhow::Result<Vec<SeccompRule>> {
        Ok(vec![
            SeccompRule::new(vec![SeccompCondition::new(
                arg,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Eq,
                0,
            )?])?,
            SeccompRule::new(vec![SeccompCondition::new(
                arg,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::Ge,
                0x8000_0000,
            )?])?,
        ])
    };

    let mut tgkill_rules = nonpositive_pid_rules(0)?;
    tgkill_rules.extend(nonpositive_pid_rules(1)?);
    let sigqueueinfo_rules = nonpositive_pid_rules(0)?;
    let mut tgsigqueueinfo_rules = nonpositive_pid_rules(0)?;
    tgsigqueueinfo_rules.extend(nonpositive_pid_rules(1)?);

    let mut rules = BTreeMap::new();
    rules.insert(libc::SYS_socket, vec![socket_rule]);
    rules.insert(libc::SYS_clone, clone_rules);

    rules.insert(libc::SYS_tgkill, tgkill_rules);
    rules.insert(libc::SYS_rt_sigqueueinfo, sigqueueinfo_rules);
    rules.insert(libc::SYS_rt_tgsigqueueinfo, tgsigqueueinfo_rules);
    for syscall in [
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_io_uring_setup,
        libc::SYS_bpf,
        libc::SYS_pidfd_getfd,
        libc::SYS_pidfd_send_signal,
    ] {
        rules.insert(syscall, Vec::new());
    }
    if profile == SeccompProfile::ProotCompat {
        rules.insert(libc::SYS_kill, nonpositive_pid_rules(0)?);
        for syscall in [libc::SYS_setsid, libc::SYS_setpgid, libc::SYS_tkill] {
            rules.insert(syscall, Vec::new());
        }
    }
    if profile == SeccompProfile::StrictNamespace {
        for syscall in [
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_chroot,
            libc::SYS_open_tree,
            libc::SYS_move_mount,
            libc::SYS_fsopen,
            libc::SYS_fsmount,
            libc::SYS_fspick,
            libc::SYS_mount_setattr,
            libc::SYS_userfaultfd,
            libc::SYS_keyctl,
        ] {
            rules.insert(syscall, Vec::new());
        }
    }
    Ok(rules)
}

/// Closing a socket never waits, whatever a program sets. An error would break programs like Tomcat,
/// which turn this option off for every connection.
#[cfg(target_os = "linux")]
fn ignored_seccomp_rules() -> anyhow::Result<BTreeMap<i64, Vec<seccompiler::SeccompRule>>> {
    use seccompiler::{SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompRule};

    let argument = |index, value: i32| {
        SeccompCondition::new(
            index,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            value as u64,
        )
    };
    let linger = SeccompRule::new(vec![
        argument(1, libc::SOL_SOCKET)?,
        argument(2, libc::SO_LINGER)?,
    ])?;
    Ok(BTreeMap::from([(libc::SYS_setsockopt, vec![linger])]))
}

#[cfg(target_os = "linux")]
fn missing_seccomp_rules(profile: SeccompProfile) -> BTreeMap<i64, Vec<seccompiler::SeccompRule>> {
    let mut rules = BTreeMap::new();
    rules.insert(libc::SYS_clone3, Vec::new());
    if profile == SeccompProfile::ProotCompat {
        // Calls with paths that proot 5.1 does not translate. `ls -l` found no files, for example.
        for syscall in [
            libc::SYS_statx,
            libc::SYS_renameat2,
            libc::SYS_execveat,
            libc::SYS_fanotify_mark,
            libc::SYS_open_tree,
            libc::SYS_openat2,
            libc::SYS_faccessat2,
        ]
        .into_iter()
        // fchmodat2 and whatever newer kernels add.
        .chain(451..512)
        {
            rules.insert(syscall, Vec::new());
        }
    }
    rules
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::{missing_seccomp_rules, untrusted_seccomp_rules};

    #[test]
    fn rules_cover_process_control_without_blocking_proot_syscalls() {
        let rules = untrusted_seccomp_rules(super::SeccompProfile::ProotCompat).unwrap();
        for syscall in [
            libc::SYS_socket,
            libc::SYS_clone,
            libc::SYS_kill,
            libc::SYS_tgkill,
            libc::SYS_rt_sigqueueinfo,
            libc::SYS_rt_tgsigqueueinfo,
            libc::SYS_tkill,
            libc::SYS_setsid,
            libc::SYS_setpgid,
            libc::SYS_unshare,
            libc::SYS_setns,
            libc::SYS_io_uring_setup,
            libc::SYS_bpf,
            libc::SYS_pidfd_getfd,
            libc::SYS_pidfd_send_signal,
        ] {
            assert!(rules.contains_key(&syscall));
        }
        assert_eq!(rules[&libc::SYS_socket].len(), 1);
        assert_eq!(rules[&libc::SYS_clone].len(), 8);
        assert_eq!(rules[&libc::SYS_kill].len(), 2);
        assert_eq!(rules[&libc::SYS_tgkill].len(), 4);
        assert_eq!(rules[&libc::SYS_rt_sigqueueinfo].len(), 2);
        assert_eq!(rules[&libc::SYS_rt_tgsigqueueinfo].len(), 4);
        assert!(rules[&libc::SYS_tkill].is_empty());
        assert!(rules[&libc::SYS_pidfd_send_signal].is_empty());
        assert!(!rules.contains_key(&libc::SYS_ptrace));
        assert!(!rules.contains_key(&libc::SYS_process_vm_readv));
        assert!(!rules.contains_key(&libc::SYS_process_vm_writev));

        let clone3 = missing_seccomp_rules(super::SeccompProfile::ProotCompat);
        assert!(clone3.contains_key(&libc::SYS_clone3));
    }

    #[test]
    fn only_proot_misses_the_calls_that_it_does_not_translate() {
        let proot = missing_seccomp_rules(super::SeccompProfile::ProotCompat);
        let namespace = missing_seccomp_rules(super::SeccompProfile::StrictNamespace);
        for syscall in [libc::SYS_statx, libc::SYS_openat2, libc::SYS_open_tree, 452] {
            assert!(proot.contains_key(&syscall));
            assert!(!namespace.contains_key(&syscall));
        }
        // The size of a filter is limited.
        super::build_untrusted_seccomp(super::SeccompProfile::ProotCompat).unwrap();
    }

    #[test]
    fn only_commands_with_their_own_processes_may_signal_process_groups() {
        let rules = untrusted_seccomp_rules(super::SeccompProfile::StrictNamespace).unwrap();
        for syscall in [
            libc::SYS_setsid,
            libc::SYS_setpgid,
            libc::SYS_kill,
            libc::SYS_tkill,
        ] {
            assert!(!rules.contains_key(&syscall));
        }
    }
}
