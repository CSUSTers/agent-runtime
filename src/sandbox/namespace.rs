use super::{ETC_PATHS, SeccompProfile, apply_untrusted_seccomp_with, landlock, set_no_new_privs};
use crate::{
    SandboxProbeResult,
    config::LandlockPolicy,
    exec::{self, DotenvMaskKind, DotenvMaskSpec, NamespaceSandboxSpec, ReadonlyPath},
    runtime_security::SHELL_PATH,
    workspace_fs::JAILS_DIRECTORY,
};
use anyhow::{Context, ensure};
use rustix::{
    fs::{Mode, OFlags, mkdirat, open, openat},
    net,
};
use std::{
    env,
    ffi::{CStr, CString},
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

/// The seccomp profile for containers in deploy/ allows exactly this argument of `unshare`.
const NAMESPACES: libc::c_int = libc::CLONE_NEWUSER
    | libc::CLONE_NEWNS
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET
    | libc::CLONE_NEWIPC;

/// The pages also count for the memory limit of the command. Without a size, the limit of a tmpfs
/// is half of the memory of the machine.
const SHM_OPTIONS: &CStr = c"mode=1777,size=64m";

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
    let jails = private_dir(&open_dir_nofollow(root)?, JAILS_DIRECTORY, create)?;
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
    if unsafe { libc::unshare(NAMESPACES) } != 0 {
        return Err(io::Error::last_os_error()).context("unshare");
    }
    fs::write("/proc/self/setgroups", "deny").context("setgroups")?;
    fs::write("/proc/self/uid_map", format!("{uid} {uid} 1\n")).context("uid_map")?;
    fs::write("/proc/self/gid_map", format!("{gid} {gid} 1\n")).context("gid_map")?;
    let pid = unsafe { libc::fork() };
    match pid {
        -1 => Err(io::Error::last_os_error())
            .context("fork (AGENT_RUNTIME_COMMAND_NPROC counts all processes of this user)"),
        0 => {
            // The monitor dies with the runtime. Without this, the command would go on.
            if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) } != 0 {
                return Err(io::Error::last_os_error()).context("pdeathsig");
            }
            Ok(())
        }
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

/// Lets the processes of a command reach each other through 127.0.0.1 and ::1.
///
/// The ioctl SIOCSIFFLAGS would be shorter. But WSL before 3.1 watches it in its network mode
/// `mirrored`, and breaks down completely if another process binds a port at the same moment.
pub(crate) fn enable_loopback() -> io::Result<()> {
    let up = (libc::IFF_UP as u32).to_ne_bytes();
    let mut request = Vec::from(32_u32.to_ne_bytes());
    request.extend(libc::RTM_NEWLINK.to_ne_bytes());
    request.extend(((libc::NLM_F_REQUEST | libc::NLM_F_ACK) as u16).to_ne_bytes());
    // Sequence number and sender, then family and type of the interface
    request.extend([0; 12]);
    // The loopback interface is always the first one of a network namespace.
    request.extend(1_i32.to_ne_bytes());
    // The flags, and which of them change
    request.extend([up, up].concat());

    let socket = net::socket_with(
        net::AddressFamily::NETLINK,
        net::SocketType::RAW,
        net::SocketFlags::CLOEXEC,
        None,
    )?;
    net::send(&socket, &request, net::SendFlags::empty())?;
    // A header of 16 bytes, then 0 or the negative number of the error
    let mut answer = [0; 20];
    net::recv(&socket, &mut answer, net::RecvFlags::empty())?;
    match i32::from_ne_bytes([answer[16], answer[17], answer[18], answer[19]]) {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(-error)),
    }
}

fn mount(source: Option<&Path>, dst: &Path, flags: libc::c_ulong) -> io::Result<()> {
    let source = source
        .map(|path| CString::new(path.as_os_str().as_bytes()))
        .transpose()?;
    let target = CString::new(dst.as_os_str().as_bytes())?;
    let source = source.as_ref().map_or(ptr::null(), |s| s.as_ptr());
    if unsafe { libc::mount(source, target.as_ptr(), ptr::null(), flags, ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn mount_new(
    kind: &CStr,
    target: &CStr,
    flags: libc::c_ulong,
    options: Option<&CStr>,
) -> io::Result<()> {
    let options = options.map_or(ptr::null(), CStr::as_ptr);
    if unsafe {
        libc::mount(
            kind.as_ptr(),
            target.as_ptr(),
            kind.as_ptr(),
            flags,
            options.cast(),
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

fn bind_readonly(src: &Path, dst: &Path) -> anyhow::Result<()> {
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
    } != 0
    {
        return Err(io::Error::last_os_error()).context("mount_setattr");
    }
    Ok(())
}

/// Shows `source` at an absolute path of the sandbox. The working directory is its root.
fn show(source: &Path, path: &Path) -> anyhow::Result<()> {
    let target = path.strip_prefix("/")?;
    if fs::metadata(source)?.is_dir() {
        fs::create_dir_all(target)?;
    } else {
        fs::create_dir_all(target.parent().unwrap())?;
        File::create_new(target)?;
    }
    bind_readonly(source, target)?;
    Ok(())
}

fn show_etc(name: &str) -> anyhow::Result<()> {
    let source = Path::new("/etc").join(name);
    match fs::symlink_metadata(&source) {
        // Some programs read the name of the time zone from the link /etc/localtime.
        Ok(metadata) if metadata.is_symlink() => {
            let target = Path::new("etc").join(name);
            fs::create_dir_all(target.parent().unwrap())?;
            symlink(fs::read_link(&source)?, target)?;
            Ok(())
        }
        Ok(_) => show(&source, &source),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        // The command could not read it either.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn mask_dotenv(mask: &DotenvMaskSpec) -> io::Result<()> {
    let path = Path::new(&mask.relative_path);
    let mut names = mask.relative_path.split('/');
    if names.any(|name| matches!(name, "" | "." | "..")) {
        return Err(io::Error::other("invalid skills mask"));
    }
    let open_target = || -> io::Result<File> {
        let parent = open_dir_nofollow(&Path::new("skills").join(path.parent().unwrap()))?;
        let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        Ok(openat(&parent, path.file_name().unwrap(), flags, Mode::empty())?.into())
    };
    let target = match open_target() {
        // It has been deleted since the scan.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        target => target?,
    };
    let metadata = target.metadata()?;
    let source = match mask.kind {
        DotenvMaskKind::File if metadata.is_file() => Path::new("/dev/null"),
        DotenvMaskKind::Directory if metadata.is_dir() => Path::new(".empty-dotenv-mask"),
        _ => return Err(io::Error::from_raw_os_error(libc::EAGAIN)),
    };
    mount(Some(source), &fd_path(&target), libc::MS_BIND)?;
    // The pre-bind fd refers to the covered inode, not the new mount.
    let bound = open_target()?;
    remount(&fd_path(&bound), libc::MS_RDONLY | libc::MS_NOEXEC)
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
    let skills = match spec
        .skills_host
        .as_deref()
        .map(open_dir_nofollow)
        .transpose()
    {
        // They have been deleted since the scan.
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        skills => skills.context("open skills")?,
    };
    let root = fd_path(&jail);
    mount(Some(&root), &root, libc::MS_BIND).context("bind jail")?;
    let bound = private_dir(&parent, &spec.command_id, false)?;
    let (before, after) = (jail.metadata()?, bound.metadata()?);
    ensure!(
        (before.dev(), before.ino()) == (after.dev(), after.ino()),
        "jail replaced"
    );
    rustix::process::fchdir(&bound)?;
    for source in ["/bin", "/usr", "/lib", "/lib64"] {
        let src = Path::new(source);
        if source == "/lib64" && !src.try_exists()? {
            continue;
        }
        let dst = src.strip_prefix("/")?;
        fs::create_dir(dst)?;
        bind_readonly(src, dst).context(source)?;
    }
    fs::create_dir("etc")?;
    for name in ETC_PATHS {
        show_etc(name).with_context(|| format!("show /etc/{name}"))?;
    }
    for ReadonlyPath { host, sandbox } in &spec.readonly_paths {
        show(host, sandbox).with_context(|| format!("show {}", host.display()))?;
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
            mask_dotenv(mask)
                .map_err(|error| match error.kind() {
                    // The operator has replaced something since the scan. That is no problem of the
                    // sandbox: the next command is prepared for what is there now.
                    io::ErrorKind::NotFound
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::InvalidInput => io::Error::from_raw_os_error(libc::EAGAIN),
                    _ => error,
                })
                .with_context(|| format!("hide /skills/{}", mask.relative_path))?;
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
    let new_flags = libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV;
    fs::create_dir("dev/shm")?;
    mount_new(c"tmpfs", c"dev/shm", new_flags, Some(SHM_OPTIONS)).context("mount /dev/shm")?;
    fs::set_permissions("dev", fs::Permissions::from_mode(0o555))?;
    mount_new(c"proc", c"proc", new_flags, None).context("mount proc")?;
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
    let spec = match prepare_probe(probe_root) {
        Ok(spec) => spec,
        Err(error) => {
            result.probe_error = Some(format!("prepare sandbox probe: {error:#}"));
            return result;
        }
    };
    let entered = enter_namespaces_and_fork(&[]).context("NamespaceEnter");
    let is_inside = entered.is_ok();
    match entered.and_then(|()| run_probe(&spec, &mut result)) {
        Ok(()) => result.namespace_ok = true,
        Err(error) => {
            let cause = error.root_cause().downcast_ref::<io::Error>();
            let is_temporary = cause.is_some_and(|cause| {
                if exec::is_disk_full(cause) {
                    // Outside, it is the limit for namespaces, which can be 0.
                    is_inside
                } else {
                    exec::is_shortage(cause)
                }
            });
            let reason = Some(format!("{error:#}"));
            if is_temporary {
                result.probe_error = reason;
            } else {
                result.namespace_error = reason;
            }
        }
    }
    result
}

fn prepare_probe(root: &Path) -> anyhow::Result<NamespaceSandboxSpec> {
    let dir = open_dir_nofollow(root).with_context(|| format!("open {}", root.display()))?;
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
        // The self-check at startup tests the paths of the operator. A problem with them does not
        // mean that namespaces do not work.
        readonly_paths: Vec::new(),
        landlock: LandlockPolicy::Auto,
    };
    ensure_anchored_jail_dir(
        Path::new("."),
        &spec.namespace_storage_key,
        &spec.command_id,
    )?;
    Ok(spec)
}

fn run_probe(spec: &NamespaceSandboxSpec, result: &mut SandboxProbeResult) -> anyhow::Result<()> {
    result.loopback_error = enable_loopback().err().map(|error| error.to_string());
    setup_pivot_root(spec).context("MountRoot")?;
    set_no_new_privs().context("NoNewPrivs")?;
    match landlock::apply_for_namespace(spec.landlock, &spec.readonly_paths) {
        Ok(abi) => result.landlock_abi = abi,
        Err(error) => result.landlock_error = Some(format!("Landlock: {error}")),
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

pub async fn probe_sandbox(workspace_root: &Path, exec_helper: &Path) -> SandboxProbeResult {
    let mut result = match probe_in_workspace(workspace_root, exec_helper).await {
        Ok(result) => result,
        Err(error) => SandboxProbeResult {
            probe_error: Some(format!("sandbox probe: {error:#}")),
            ..Default::default()
        },
    };
    // There is no Landlock, or the probe has failed before. Commands in proot use it, too.
    if result.landlock_abi == 0 && result.landlock_error.is_none() {
        match landlock::probe_abi() {
            Ok(abi) => result.landlock_abi = abi,
            Err(error) => result.landlock_error = Some(format!("Landlock: {error}")),
        }
    }
    match probe_proot(SHELL_PATH).await {
        Ok(kill_on_exit) => {
            result.proot_ok = true;
            result.proot_kill_on_exit = kill_on_exit;
        }
        Err(error) => result.proot_error = Some(format!("{error:#}")),
    }
    result
}

/// Whether proot knows the option `--kill-on-exit`. The self-check tests whether it can run a
/// command.
async fn probe_proot(path: &str) -> anyhow::Result<bool> {
    // The launcher searches there, too.
    let program = env::split_paths(path)
        .map(|directory| directory.join("proot"))
        .find(|program| program.is_file())
        .with_context(|| format!("proot not found in {path}"))?;
    let help = tokio::process::Command::new(&program)
        .arg("--help")
        .env_clear()
        .env("PATH", path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let help = tokio::time::timeout(exec::EXEC_STARTUP_TIMEOUT, help)
        .await
        .map_err(anyhow::Error::from)
        .and_then(|output| Ok(output?))
        .with_context(|| format!("run {}", program.display()))?;
    ensure!(
        help.status.success(),
        "{} --help: {}: {}",
        program.display(),
        help.status,
        String::from_utf8_lossy(&help.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&help.stdout).contains("--kill-on-exit"))
}

/// Creates a private directory below `.runtime-jails`, which no request can reach.
pub(crate) fn create_private_dir(root: &Path, prefix: &str) -> anyhow::Result<PathBuf> {
    let jails = open_dir_nofollow(root)
        .and_then(|root| private_dir(&root, JAILS_DIRECTORY, true))
        .with_context(|| format!("open {JAILS_DIRECTORY} in {}", root.display()))?;
    let mut nonce = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let name = format!("{prefix}{}", crate::hex_string(&nonce));
    mkdirat(&jails, name.as_str(), Mode::RWXU)?;
    Ok(root.join(JAILS_DIRECTORY).join(name))
}

async fn probe_in_workspace(root: &Path, helper: &Path) -> anyhow::Result<SandboxProbeResult> {
    let path = create_private_dir(root, ".probe-")?;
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
        .spawn()
        .with_context(|| format!("start {}", helper.display()))?;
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
            anyhow::bail!(
                "no result within {:?}",
                exec::EXEC_NAMESPACE_STARTUP_TIMEOUT
            );
        }
    };
    ensure!(output.status.success(), "helper {}", output.status);
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::sandbox_support::write_script;

    #[test]
    fn the_seccomp_profile_for_containers_allows_these_namespaces() {
        let profile = include_str!("../../deploy/agent-runtime-seccomp.json");
        let profile: serde_json::Value = serde_json::from_str(profile).unwrap();
        let rules = profile["syscalls"].as_array().unwrap().iter();
        let unshare = rules
            .filter(|rule| {
                let names = rule["names"].as_array().unwrap();
                names.contains(&"unshare".into())
            })
            .collect::<Vec<_>>();
        assert_eq!(unshare.len(), 1);
        assert_eq!(unshare[0]["action"], "SCMP_ACT_ALLOW");
        assert_eq!(
            unshare[0]["args"],
            serde_json::json!([{"index": 0, "op": "SCMP_CMP_EQ", "value": NAMESPACES}])
        );
    }

    #[tokio::test]
    async fn proot_must_run_and_tells_its_options() {
        for (script, expected) in [
            ("echo 'Options: --kill-on-exit'", Ok(true)),
            ("echo 'Options: -r'", Ok(false)),
            (
                "echo 'library missing' >&2; exit 127",
                Err("library missing"),
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let program = directory.path().join("proot");
            write_script(&program, &format!("#!/bin/sh\n{script}\n"));

            let result = probe_proot(directory.path().to_str().unwrap()).await;

            match (result, expected) {
                (Ok(result), Ok(expected)) => assert_eq!(result, expected, "{script}"),
                (Err(error), Err(expected)) => {
                    assert!(format!("{error:#}").contains(expected), "{error:#}");
                }
                (result, _) => panic!("{script}: {result:?}"),
            }
        }
        let error = probe_proot("/missing").await.unwrap_err();
        assert!(error.to_string().contains("not found in /missing"));
    }
}
