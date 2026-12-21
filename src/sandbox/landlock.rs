use crate::config::LandlockPolicy;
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
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_SYM: u64 = 1 << 12;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1;
const SCOPE_SIGNAL: u64 = 2;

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

pub fn apply_for_namespace(policy: LandlockPolicy) -> Result<u32, String> {
    if policy == LandlockPolicy::Off {
        return Ok(0);
    }
    match probe_abi().and_then(restrict) {
        Ok(abi) => Ok(abi),
        Err(error)
            if policy == LandlockPolicy::Auto
                && matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EOPNOTSUPP)) =>
        {
            Ok(0)
        }
        Err(error) => Err(format!("Landlock: {error}")),
    }
}

fn restrict(abi: u32) -> io::Result<u32> {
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
        scoped: if abi >= 6 {
            SCOPE_SIGNAL | SCOPE_ABSTRACT_UNIX_SOCKET
        } else {
            0
        },
    };
    let fd = unsafe { libc::syscall(444, &attr, size_of::<RulesetAttr>(), 0_u32) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let allow = |path: &str, access: u64| -> io::Result<()> {
        let parent = open(path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())?;
        let rule = PathBeneathAttr {
            allowed_access: access & handled_access_fs,
            parent_fd: parent.as_raw_fd(),
        };
        if unsafe { libc::syscall(445, ruleset.as_raw_fd(), 1_u32, &rule, 0_u32) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    let read = READ_FILE | READ_DIR;
    for path in ["/workspace", "/tmp"] {
        allow(
            path,
            read | EXECUTE
                | WRITE_FILE
                | REMOVE_FILE
                | REMOVE_DIR
                | MAKE_REG
                | MAKE_DIR
                | MAKE_SYM
                | MAKE_FIFO
                | REFER
                | TRUNCATE,
        )?;
    }
    for path in ["/bin", "/usr", "/lib", "/lib64"] {
        if Path::new(path).try_exists()? {
            allow(path, read | EXECUTE)?;
        }
    }
    for path in ["/etc", "/skills", "/proc"] {
        if path != "/skills" || Path::new(path).try_exists()? {
            allow(path, read)?;
        }
    }
    allow("/dev", READ_DIR)?;
    for path in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
        allow(path, READ_FILE | WRITE_FILE | TRUNCATE)?;
    }
    if unsafe { libc::syscall(446, ruleset.as_raw_fd(), 0_u32) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(abi)
}
