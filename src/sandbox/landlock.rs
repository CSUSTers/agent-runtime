use crate::{
    config::LandlockPolicy,
    exec::{HostPaths, ReadonlyPath},
};
use rustix::fs::{Mode, OFlags, open};
use std::{
    io,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    path::Path,
};

const EXECUTE: u64 = 1;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const MAKE_SOCK: u64 = 1 << 9;
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_SYM: u64 = 1 << 12;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;
const READ: u64 = READ_FILE | READ_DIR;
const READ_WRITE: u64 = READ
    | EXECUTE
    | WRITE_FILE
    | REMOVE_FILE
    | REMOVE_DIR
    | MAKE_REG
    | MAKE_DIR
    | MAKE_SYM
    | MAKE_FIFO
    | MAKE_SOCK
    | REFER
    | TRUNCATE;
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1;
const SCOPE_SIGNAL: u64 = 2;
const SCOPE_ABI: u32 = 6;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

pub fn probe_abi() -> io::Result<u32> {
    if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        return Err(io::Error::from_raw_os_error(libc::ENOSYS));
    }
    let abi = unsafe { libc::syscall(444, std::ptr::null::<RulesetAttr>(), 0_usize, 1_u32) };
    u32::try_from(abi).map_err(|_| io::Error::last_os_error())
}

type Allow<'a> = &'a dyn Fn(&Path, u64) -> io::Result<()>;

/// Returns the ABI that is used, or 0 without Landlock.
fn apply(
    policy: LandlockPolicy,
    add_rules: impl FnOnce(Allow<'_>) -> io::Result<()>,
) -> io::Result<u32> {
    if policy == LandlockPolicy::Off {
        return Ok(0);
    }
    match probe_abi().and_then(|abi| restrict(abi, add_rules)) {
        Err(error)
            if policy == LandlockPolicy::Auto
                && matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EOPNOTSUPP)) =>
        {
            Ok(0)
        }
        result => result,
    }
}

fn restrict(abi: u32, add_rules: impl FnOnce(Allow<'_>) -> io::Result<()>) -> io::Result<u32> {
    let handled_access_fs = match abi {
        0 => return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
        1 => REFER - 1,
        2 => TRUNCATE - 1,
        3 | 4 => IOCTL_DEV - 1,
        _ => (IOCTL_DEV << 1) - 1,
    };
    let attr = RulesetAttr {
        handled_access_fs,
        handled_access_net: 0,
        scoped: if abi >= SCOPE_ABI {
            SCOPE_SIGNAL | SCOPE_ABSTRACT_UNIX_SOCKET
        } else {
            0
        },
    };
    let ruleset = create_ruleset(&attr)?;
    let allow = |path: &Path, access: u64| -> io::Result<()> {
        let parent = open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())?;
        // The kernel rejects rights for directories on a file.
        let file_access = if rustix::fs::fstat(&parent)?.st_mode & libc::S_IFMT == libc::S_IFDIR {
            u64::MAX
        } else {
            EXECUTE | READ_FILE | WRITE_FILE | TRUNCATE | IOCTL_DEV
        };
        let rule = PathBeneathAttr {
            allowed_access: access & file_access & handled_access_fs,
            parent_fd: parent.as_raw_fd(),
        };
        if unsafe { libc::syscall(445, ruleset.as_raw_fd(), 1_u32, &rule, 0_u32) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    add_rules(&allow)?;
    enforce(&ruleset)?;
    Ok(abi)
}

pub fn apply_for_namespace(policy: LandlockPolicy, extra: &[ReadonlyPath]) -> io::Result<u32> {
    apply(policy, |allow| {
        for path in ["/workspace", "/tmp", "/dev/shm"] {
            allow(Path::new(path), READ_WRITE)?;
        }
        for path in ["/bin", "/usr", "/lib", "/lib64", "/skills"] {
            if Path::new(path).try_exists()? {
                allow(Path::new(path), READ | EXECUTE)?;
            }
        }
        for ReadonlyPath { sandbox, .. } in extra {
            allow(sandbox, READ | EXECUTE)?;
        }
        for path in ["/etc", "/proc"] {
            allow(Path::new(path), READ)?;
        }
        // Names only. Every directory below allows this, too.
        allow(Path::new("/"), READ_DIR)?;
        for path in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
            allow(Path::new(path), READ_FILE | WRITE_FILE | TRUNCATE)?;
        }
        Ok(())
    })
}

/// Commands in proot see the file system of the host, so this names host paths. Since kernel 6.12
/// it also keeps commands from signaling the runtime and other commands.
pub fn apply_for_proot(policy: LandlockPolicy, files: &HostPaths) -> io::Result<u32> {
    apply(policy, |allow| {
        for path in &files.writable {
            allow(path, READ_WRITE)?;
        }
        for path in &files.readonly {
            allow(path, READ | EXECUTE)?;
        }
        allow(Path::new("/dev/null"), READ_FILE | WRITE_FILE | TRUNCATE)
    })
}

fn create_ruleset(attr: &RulesetAttr) -> io::Result<OwnedFd> {
    let fd = unsafe { libc::syscall(444, attr, size_of::<RulesetAttr>(), 0_u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

fn enforce(ruleset: &OwnedFd) -> io::Result<()> {
    if unsafe { libc::syscall(446, ruleset.as_raw_fd(), 0_u32) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
