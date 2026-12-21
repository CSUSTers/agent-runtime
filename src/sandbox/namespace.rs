use super::{SeccompProfile, apply_untrusted_seccomp_with, landlock, set_no_new_privs};
use crate::{
    SandboxProbeResult,
    config::LandlockPolicy,
    exec::{self, DotenvMaskKind, DotenvMaskSpec, NamespaceSandboxSpec},
};
use anyhow::{Context, ensure};
use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use std::{
    env,
    ffi::CString,
    fs::{self, File},
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, PermissionsExt, symlink},
        },
    },
    path::{Component, Path, PathBuf},
    process::Stdio,
    ptr,
};

const DIR_FLAGS: OFlags = OFlags::PATH
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(crate) fn open_dir_nofollow(path: &Path) -> io::Result<File> {
    let mut dir = open(
        if path.is_absolute() { "/" } else { "." },
        DIR_FLAGS,
        Mode::empty(),
    )?;
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => dir = openat(&dir, name, DIR_FLAGS, Mode::empty())?,
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    Ok(dir.into())
}

fn private_dir(parent: &File, name: &str, create: bool) -> io::Result<File> {
    if Path::new(name).file_name() != Some(name.as_ref()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if create
        && let Err(error) = mkdirat(parent, name, Mode::RWXU)
        && error != rustix::io::Errno::EXIST
    {
        return Err(error.into());
    }
    let dir = File::from(openat(parent, name, DIR_FLAGS, Mode::empty())?);
    let metadata = dir.metadata()?;
    if metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o7022 != 0
        || metadata.mode() & 0o0700 != 0o0700
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(dir)
}

fn jail_parent(root: &Path, key: &str, create: bool) -> io::Result<File> {
    let jails = private_dir(&open_dir_nofollow(root)?, ".runtime-jails", create)?;
    private_dir(&jails, key, create)
}

pub fn ensure_anchored_jail_dir(root: &Path, key: &str, command_id: &str) -> io::Result<()> {
    private_dir(&jail_parent(root, key, true)?, command_id, true)?;
    Ok(())
}

pub(crate) fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(crate) fn enter_namespaces_and_fork(parent_close: &[i32]) -> anyhow::Result<()> {
    let uid = rustix::process::geteuid().as_raw();
    let gid = rustix::process::getegid().as_raw();
    let flags = libc::CLONE_NEWUSER
        | libc::CLONE_NEWNS
        | libc::CLONE_NEWPID
        | libc::CLONE_NEWNET
        | libc::CLONE_NEWIPC;
    if unsafe { libc::unshare(flags) } != 0 {
        return Err(io::Error::last_os_error()).context("unshare");
    }
    fs::write("/proc/self/setgroups", "deny").context("setgroups")?;
    fs::write("/proc/self/uid_map", format!("{uid} {uid} 1\n")).context("uid_map")?;
    fs::write("/proc/self/gid_map", format!("{gid} {gid} 1\n")).context("gid_map")?;
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(io::Error::last_os_error()).context("fork"),
        0 => Ok(()),
        _ => monitor_pid_one(pid, parent_close),
    }
}

fn monitor_pid_one(pid: libc::pid_t, parent_close: &[i32]) -> ! {
    unsafe {
        for &fd in parent_close {
            libc::close(fd);
        }
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
            libc::kill(pid, libc::SIGKILL);
        }
        let mut status = 0;
        while libc::waitpid(pid, &mut status, 0) == -1 {
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                libc::_exit(78);
            }
        }
        if libc::WIFEXITED(status) {
            libc::_exit(libc::WEXITSTATUS(status));
        }
        let sig = libc::WTERMSIG(status);
        libc::signal(sig, libc::SIG_DFL);
        let mut unblock = std::mem::zeroed();
        libc::sigemptyset(&mut unblock);
        libc::sigaddset(&mut unblock, sig);
        libc::sigprocmask(libc::SIG_UNBLOCK, &unblock, ptr::null_mut());
        libc::kill(libc::getpid(), sig);
        libc::_exit(128 + sig);
    }
}

fn mount(source: Option<&Path>, dst: &Path, flags: libc::c_ulong) -> io::Result<()> {
    let source = source
        .map(|path| CString::new(path.as_os_str().as_bytes()))
        .transpose()?;
    let target = CString::new(dst.as_os_str().as_bytes())?;
    let kind = if source.as_deref() == Some(c"proc") {
        c"proc".as_ptr()
    } else {
        ptr::null()
    };
    if unsafe {
        libc::mount(
            source.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
            target.as_ptr(),
            kind,
            flags,
            ptr::null(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn preserved_mount_flags(path: &Path) -> io::Result<libc::c_ulong> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let flags = unsafe { stat.assume_init() }.f_flag;
    let mut preserved = flags
        & (libc::MS_NOATIME
            | libc::MS_NODIRATIME
            | libc::MS_NOEXEC
            | libc::MS_NOSUID
            | libc::MS_NODEV);
    if flags & libc::ST_RELATIME != 0 {
        preserved |= libc::MS_RELATIME;
    }
    Ok(preserved)
}

fn remount(dst: &Path, flags: libc::c_ulong) -> io::Result<()> {
    mount(
        None,
        dst,
        libc::MS_REMOUNT
            | libc::MS_BIND
            | preserved_mount_flags(dst)?
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | flags,
    )
}

fn bind_readonly(src: &Path, dst: &Path) -> io::Result<()> {
    mount(Some(src), dst, libc::MS_BIND | libc::MS_REC)?;
    let target = CString::new(dst.as_os_str().as_bytes())?;
    let mut attr: libc::mount_attr = unsafe { std::mem::zeroed() };
    attr.attr_set = libc::MOUNT_ATTR_RDONLY | libc::MOUNT_ATTR_NOSUID | libc::MOUNT_ATTR_NODEV;
    if unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::AT_RECURSIVE,
            &attr,
            size_of::<libc::mount_attr>(),
        )
    } == 0
    {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::ENOSYS) {
        return Err(error);
    }
    let base = fs::canonicalize(dst)?;
    let mut found = false;
    for line in fs::read_to_string("/proc/self/mountinfo")?.lines() {
        let field = line
            .split_ascii_whitespace()
            .nth(4)
            .ok_or(io::ErrorKind::InvalidData)?;
        let path = PathBuf::from(
            field
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\"),
        );
        if path.starts_with(&base) {
            remount(&path, libc::MS_RDONLY)?;
            found |= path == base;
        }
    }
    if !found {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(())
}

fn mask_dotenv(mask: &DotenvMaskSpec) -> anyhow::Result<()> {
    let path = Path::new(&mask.relative_path);
    ensure!(
        mask.relative_path
            .split('/')
            .all(|s| !matches!(s, "" | "." | "..")),
        "invalid skills mask"
    );
    let parent = open_dir_nofollow(&Path::new("skills").join(path.parent().unwrap()))?;
    let name = path.file_name().unwrap();
    let target = File::from(openat(
        &parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let metadata = target.metadata()?;
    let source = match mask.kind {
        DotenvMaskKind::File if metadata.is_file() => Path::new("/dev/null"),
        DotenvMaskKind::Directory if metadata.is_dir() => Path::new(".empty-dotenv-mask"),
        _ => anyhow::bail!("skills mask type changed"),
    };
    mount(Some(source), &fd_path(&target), libc::MS_BIND)?;
    // The pre-bind fd refers to the covered inode, not the new mount.
    let bound = File::from(openat(
        &parent,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    remount(&fd_path(&bound), libc::MS_RDONLY | libc::MS_NOEXEC)?;
    Ok(())
}

pub(crate) fn setup_pivot_root(spec: &NamespaceSandboxSpec) -> anyhow::Result<()> {
    mount(None, Path::new("/"), libc::MS_REC | libc::MS_PRIVATE).context("private mounts")?;
    let parent = jail_parent(
        &spec.workspace_root_host,
        &spec.namespace_storage_key,
        false,
    )?;
    let jail = private_dir(&parent, &spec.command_id, false)?;
    let workspace = open_dir_nofollow(&spec.workspace_host).context("open workspace")?;
    let skills = spec
        .skills_host
        .as_deref()
        .map(open_dir_nofollow)
        .transpose()
        .context("open skills")?;
    let root = fd_path(&jail);
    mount(Some(&root), &root, libc::MS_BIND).context("bind jail")?;
    let bound = private_dir(&parent, &spec.command_id, false)?;
    let (before, after) = (jail.metadata()?, bound.metadata()?);
    ensure!(
        (before.dev(), before.ino()) == (after.dev(), after.ino()),
        "jail replaced"
    );
    rustix::process::fchdir(&bound)?;
    for source in ["/bin", "/usr", "/lib", "/lib64", "/etc"] {
        let src = Path::new(source);
        if source == "/lib64" && !src.try_exists()? {
            continue;
        }
        let dst = src.strip_prefix("/")?;
        fs::create_dir(dst)?;
        bind_readonly(src, dst).context(source)?;
    }
    for name in ["workspace", "tmp", "dev", "proc", ".old_root"] {
        fs::create_dir(name)?;
    }
    for (src, dst) in [
        (fd_path(&workspace), "workspace"),
        (PathBuf::from("tmp"), "tmp"),
    ] {
        mount(Some(&src), Path::new(dst), libc::MS_BIND).context(dst)?;
        remount(Path::new(dst), 0).context(dst)?;
    }
    if let Some(skills) = skills {
        fs::create_dir("skills")?;
        bind_readonly(&fd_path(&skills), Path::new("skills")).context("skills")?;
        if spec
            .skills_dotenv_masks
            .iter()
            .any(|mask| mask.kind == DotenvMaskKind::Directory)
        {
            fs::create_dir(".empty-dotenv-mask")?;
        }
        for mask in &spec.skills_dotenv_masks {
            mask_dotenv(mask).context("mask skills dotenv")?;
        }
    }
    for device in ["dev/null", "dev/zero", "dev/random", "dev/urandom"] {
        File::create_new(device)?;
        mount(
            Some(&Path::new("/").join(device)),
            Path::new(device),
            libc::MS_BIND,
        )
        .context(device)?;
    }
    symlink("/proc/self/fd", "dev/fd")?;
    for (index, name) in ["dev/stdin", "dev/stdout", "dev/stderr"]
        .into_iter()
        .enumerate()
    {
        symlink(format!("fd/{index}"), name)?;
    }
    fs::set_permissions("dev", fs::Permissions::from_mode(0o555))?;
    mount(
        Some(Path::new("proc")),
        Path::new("proc"),
        libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV,
    )
    .context("mount proc")?;
    if unsafe { libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".old_root".as_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("pivot_root");
    }
    env::set_current_dir("/")?;
    if unsafe { libc::umount2(c"/.old_root".as_ptr(), libc::MNT_DETACH) } != 0 {
        return Err(io::Error::last_os_error()).context("detach old root");
    }
    fs::remove_dir("/.old_root")?;
    remount(Path::new("/"), libc::MS_RDONLY).context("seal jail")?;
    Ok(())
}

pub fn probe_namespace_in_helper(probe_root: &Path) -> SandboxProbeResult {
    let mut result = SandboxProbeResult::default();
    match run_probe(probe_root, &mut result) {
        Ok(()) => result.namespace_ok = true,
        Err(error) => result.namespace_error = Some(format!("{error:#}")),
    }
    result
}

fn run_probe(root: &Path, result: &mut SandboxProbeResult) -> anyhow::Result<()> {
    let dir = open_dir_nofollow(root).context("open probe root")?;
    rustix::process::fchdir(&dir)?;
    drop(dir);
    fs::create_dir("workspace")?;
    fs::create_dir("skills")?;
    fs::create_dir("skills/nested")?;
    fs::create_dir("skills/nested/.env")?;
    fs::write("skills/nested/.env/hidden", b"hidden")?;
    fs::write("skills/.env", b"hidden")?;
    let spec = NamespaceSandboxSpec {
        workspace_root_host: PathBuf::from("."),
        namespace_storage_key: "workspace".into(),
        command_id: "probe".into(),
        workspace_host: PathBuf::from("workspace"),
        skills_host: Some(PathBuf::from("skills")),
        skills_dotenv_masks: vec![
            DotenvMaskSpec {
                relative_path: ".env".into(),
                kind: DotenvMaskKind::File,
            },
            DotenvMaskSpec {
                relative_path: "nested/.env".into(),
                kind: DotenvMaskKind::Directory,
            },
        ],
        landlock: LandlockPolicy::Auto,
    };
    ensure_anchored_jail_dir(
        Path::new("."),
        &spec.namespace_storage_key,
        &spec.command_id,
    )?;
    enter_namespaces_and_fork(&[]).context("NamespaceEnter")?;
    setup_pivot_root(&spec).context("MountRoot")?;
    set_no_new_privs().context("NoNewPrivs")?;
    match landlock::apply_for_namespace(spec.landlock) {
        Ok(0) => result.landlock_error = Some("Landlock unavailable (ENOSYS or EOPNOTSUPP)".into()),
        Ok(abi) => {
            result.landlock_ok = true;
            result.landlock_abi = abi;
        }
        Err(error) => result.landlock_error = Some(error),
    }
    File::create("/dev/null").context("open /dev/null")?;
    fs::write("/tmp/probe", b"ok").context("write /tmp")?;
    ensure!(
        File::create_new("/etc/.runtime-probe").is_err(),
        "writable /etc"
    );
    ensure!(
        fs::metadata("/skills/.env")?.len() == 0
            && fs::read_dir("/skills/nested/.env")?.next().is_none(),
        "unmasked skills dotenv"
    );
    apply_untrusted_seccomp_with(SeccompProfile::StrictNamespace).context("Seccomp")?;
    ensure!(
        unsafe { libc::syscall(libc::SYS_ptrace, libc::PTRACE_TRACEME, 0, 0, 0) } == -1
            && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM),
        "ptrace not denied"
    );
    Ok(())
}

pub async fn probe_sandbox(
    workspace_root: &Path,
    exec_helper: &Path,
    policy: LandlockPolicy,
) -> SandboxProbeResult {
    let mut result = match probe_in_workspace(workspace_root, exec_helper).await {
        Ok(result) => result,
        Err(error) => SandboxProbeResult {
            namespace_error: Some(format!("sandbox probe: {error:#}")),
            ..Default::default()
        },
    };
    if policy == LandlockPolicy::Off {
        result.landlock_ok = false;
        result.landlock_abi = 0;
        result.landlock_error = None;
    }
    result.proot_ok = env::var_os("PATH").is_some_and(|path| {
        env::split_paths(&path).any(|dir| {
            let program = dir.join("proot");
            program.is_file() && rustix::fs::access(program, rustix::fs::Access::EXEC_OK).is_ok()
        })
    });
    result.proot_error = (!result.proot_ok).then(|| "proot executable not found in PATH".into());
    result
}

async fn probe_in_workspace(root: &Path, helper: &Path) -> anyhow::Result<SandboxProbeResult> {
    let jails = private_dir(&open_dir_nofollow(root)?, ".runtime-jails", true)?;
    let mut nonce = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let name = format!(".probe-{}", crate::hex_string(&nonce));
    mkdirat(&jails, name.as_str(), Mode::RWXU)?;
    let path = root.join(".runtime-jails").join(name);
    let result = run_probe_helper(helper, &path).await;
    exec::cleanup_directory(Some(&path))
        .await
        .context("cleanup probe")?;
    result
}

async fn run_probe_helper(helper: &Path, path: &Path) -> anyhow::Result<SandboxProbeResult> {
    let child = tokio::process::Command::new(helper)
        .arg("--probe-sandbox")
        .arg(path)
        .env_clear()
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let pid = child.id().unwrap() as i32;
    let output = child.wait_with_output();
    tokio::pin!(output);
    let output = match tokio::time::timeout(exec::EXEC_NAMESPACE_STARTUP_TIMEOUT, &mut output).await
    {
        Ok(output) => output?,
        Err(_) => {
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = output.await;
            anyhow::bail!("helper timeout");
        }
    };
    ensure!(output.status.success(), "helper {}", output.status);
    Ok(serde_json::from_slice(&output.stdout)?)
}
