#![cfg(target_os = "linux")]

use agent_runtime::{
    config::LandlockPolicy,
    exec::{
        COMMAND_CONTROL_FD, DotenvMaskKind, DotenvMaskSpec, ExecInitStage, ExecSandboxSpec,
        ExecSpec, ExecStartupOutcome, ExecStatusRecord, NamespaceSandboxSpec, RlimitSpec,
        install_exec_fds, spawn_exec_helper,
    },
    sandbox::{
        SeccompProfile, apply_untrusted_seccomp_with, landlock,
        namespace::{ensure_anchored_jail_dir, probe_sandbox},
    },
};
use std::{
    fs,
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::symlink,
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::Command,
    time::Instant,
};

const HELPER: &str = env!("CARGO_BIN_EXE_agent-runtime-exec");

#[test]
fn strict_namespace_syscalls() {
    let in_jail = std::process::id() == 1 && std::env::var_os("AGENT_FETCH_CONTROL_FD").is_some();
    if !in_jail {
        apply_untrusted_seccomp_with(SeccompProfile::StrictNamespace).unwrap();
    }
    let denied = |number| {
        let result = unsafe { libc::syscall(number, 0, 0, 0, 0, 0, 0) };
        assert_eq!(result, -1, "syscall {number}");
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM),
            "syscall {number}"
        );
    };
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
        libc::SYS_unshare,
        libc::SYS_rt_sigqueueinfo,
    ] {
        denied(syscall);
        #[cfg(target_arch = "x86_64")]
        denied(syscall | 0x4000_0000);
    }
    #[cfg(target_arch = "x86_64")]
    for compat in [521, 539, 540] {
        denied(compat | 0x4000_0000);
    }
    assert_eq!(
        unsafe { libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0) },
        -1
    );
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));
    if in_jail {
        if landlock::probe_abi().is_ok() {
            let error = std::os::unix::net::UnixListener::bind("/workspace/socket").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        }
        assert_eq!(
            unsafe { libc::write(COMMAND_CONTROL_FD, b"ok".as_ptr().cast(), 2) },
            2
        );
    }
}

#[test]
fn rejects_invalid_helper_arguments_and_jail_symlinks() {
    for args in [
        vec![],
        vec!["--config-fd", "03"],
        vec!["--config-fd", "3", "extra"],
        vec!["--probe-sandbox"],
        vec!["--probe-sandbox", ".", "extra"],
        vec!["--unknown", "3"],
    ] {
        assert_eq!(
            Command::new(HELPER).args(args).status().unwrap().code(),
            Some(78)
        );
    }
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), root.path().join(".runtime-jails")).unwrap();
    assert!(ensure_anchored_jail_dir(root.path(), "workspace", "command").is_err());
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
}

fn spec(root: &Path, id: &str, cwd: &str, command: &str, policy: LandlockPolicy) -> ExecSpec {
    ensure_anchored_jail_dir(root, "workspace", id).unwrap();
    ExecSpec {
        sandbox: ExecSandboxSpec::Namespace(NamespaceSandboxSpec {
            workspace_root_host: root.into(),
            namespace_storage_key: "workspace".into(),
            command_id: id.into(),
            workspace_host: root.join("workspace"),
            skills_host: Some(root.join("skills")),
            skills_dotenv_masks: vec![
                DotenvMaskSpec {
                    relative_path: ".env".into(),
                    kind: DotenvMaskKind::File,
                },
                DotenvMaskSpec {
                    relative_path: "sub/.env".into(),
                    kind: DotenvMaskKind::Directory,
                },
            ],
            landlock: policy,
        }),
        cgroup_procs: root.join("cgroup.procs"),
        program: "/bin/bash".into(),
        args: vec!["-lc".into(), command.into()],
        cwd: cwd.into(),
        env: vec![
            ("PATH".into(), "/bin:/usr/bin".into()),
            ("HOME".into(), "/tmp".into()),
            ("AGENT_FETCH_CONTROL_FD".into(), "4".into()),
        ],
        rlimits: RlimitSpec::approved_defaults(),
    }
}

fn check_control_and_seccomp(root: &Path, policy: LandlockPolicy) {
    fs::copy(
        std::env::current_exe().unwrap(),
        root.join("workspace/check"),
    )
    .unwrap();
    let mut spec = spec(root, "control", "/workspace", "", policy);
    spec.program = "/workspace/check".into();
    spec.args = vec!["--exact".into(), "strict_namespace_syscalls".into()];
    let config = root.join("exec.json");
    fs::write(&config, serde_json::to_vec(&spec).unwrap()).unwrap();
    let config = fs::File::open(config).unwrap();
    let mut pair = [-1; 2];
    assert_eq!(
        unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                pair.as_mut_ptr(),
            )
        },
        0
    );
    let mut control = unsafe { fs::File::from_raw_fd(pair[0]) };
    let source = unsafe { fs::File::from_raw_fd(pair[1]) };
    let (mut reader, writer) = UnixStream::pair().unwrap();
    let mut command = Command::new(HELPER);
    command.args(["--config-fd", "3"]).env_clear();
    unsafe {
        command.pre_exec(move || {
            install_exec_fds(config.as_raw_fd(), source.as_raw_fd(), writer.as_raw_fd())
        });
    }
    let output = command.output().unwrap();
    drop(command);
    let mut status = vec![];
    reader.read_to_end(&mut status).unwrap();
    assert_eq!(status, [1, 2, 0, 0]);
    assert!(output.status.success(), "{output:?}");
    let mut reply = [0; 2];
    control.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"ok");
}

#[tokio::test]
async fn namespace_probe_and_real_commands() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let probe = probe_sandbox(root, Path::new(HELPER), LandlockPolicy::Auto).await;
    eprintln!("probe={}", serde_json::to_string(&probe).unwrap());
    assert!(
        fs::read_dir(root.join(".runtime-jails"))
            .unwrap()
            .next()
            .is_none()
    );
    if let Some(reason) = probe.namespace_error.as_deref()
        && reason.starts_with("NamespaceEnter: unshare:")
    {
        eprintln!("SKIP: unprivileged namespaces unavailable: {reason}");
        return;
    }
    assert!(probe.namespace_ok, "{:?}", probe.namespace_error);
    let policy = match landlock::probe_abi() {
        Ok(abi) => {
            assert!(probe.landlock_ok && abi > 0, "{:?}", probe.landlock_error);
            assert_eq!(probe.landlock_abi, abi);
            LandlockPolicy::Required
        }
        Err(error) => {
            assert!(matches!(
                error.raw_os_error(),
                Some(libc::ENOSYS | libc::EOPNOTSUPP)
            ));
            assert!(!probe.landlock_ok && probe.landlock_abi == 0);
            LandlockPolicy::Auto
        }
    };
    fs::create_dir_all(root.join("workspace/sub")).unwrap();
    fs::create_dir_all(root.join("skills/sub/.env")).unwrap();
    fs::create_dir(root.join("other")).unwrap();
    for name in [
        "skills/sub/.env/secret",
        "skills/.env",
        "other/secret",
        "cgroup.procs",
    ] {
        fs::write(root.join(name), b"secret").unwrap();
    }
    fs::write(root.join("skills/sub/visible"), b"ok").unwrap();
    let script = r#"set -eu
        test "$$" = 1
        test "$(pwd)" = "$PWD"
        test "$(cat /skills/sub/visible)" = ok
        test ! -e /runtime && test ! -e /run/agent-fetch && test ! -e /run/secrets || exit 2
        test ! -e /workspace/../other/secret
        test ! -s /skills/.env
        test ! -e /skills/sub/.env/secret
        test ! -e /tmp/private
        : > /tmp/private
        : > /dev/null
        printf data > /workspace/file
        mv /workspace/file /workspace/renamed
        ln -sf renamed /workspace/link
        test "$(cat /workspace/link)" = data
        for p in /etc/new /skills/sub/visible /dev/new; do
            if (echo bad > "$p") 2>/dev/null; then exit 3; fi
        done
        for p in /workspace /tmp; do
            awk -v p="$p" '$5==p && $6~/nosuid/ && $6~/nodev/ {ok=1} END{exit !ok}' /proc/self/mountinfo
        done
        awk '$5~/^\/(etc|skills)(\/|$)/ && $6!~/^ro,/ {exit 1}' /proc/self/mountinfo
        set -- /proc/[0-9]*
        test "$#" = 1 && test "$1" = /proc/1 || exit 4
        if bash -c 'kill -9 $$'; then exit 5; else test "$?" = 137; fi
        pwd
    "#;
    for (id, cwd) in [
        ("sub", "/workspace/sub"),
        ("skills", "/skills/sub"),
        ("root", "/workspace"),
    ] {
        let mut command = spec(root, id, cwd, script, policy);
        if id == "root" {
            let ExecSandboxSpec::Namespace(ns) = &mut command.sandbox else {
                unreachable!()
            };
            for index in 0..254 {
                let path = format!("{index}/.env");
                fs::create_dir(root.join(format!("skills/{index}"))).unwrap();
                fs::write(root.join("skills").join(&path), b"hidden").unwrap();
                ns.skills_dotenv_masks.push(DotenvMaskSpec {
                    relative_path: path,
                    kind: DotenvMaskKind::File,
                });
            }
            command.args[1].push_str("for p in /skills/[0-9]*/.env; do test ! -s \"$p\"; done");
        }
        let started = Instant::now();
        let mut spawned = spawn_exec_helper(Path::new(HELPER), &command).unwrap();
        assert_eq!(
            spawned.wait_for_startup().await.unwrap(),
            ExecStartupOutcome::TargetExecSucceeded
        );
        let ExecSandboxSpec::Namespace(ns) = &command.sandbox else {
            unreachable!()
        };
        eprintln!(
            "cwd={cwd} masks={} startup={:?}",
            ns.skills_dotenv_masks.len(),
            started.elapsed()
        );
        let output = spawned.child.wait_with_output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), cwd);
    }
    check_control_and_seccomp(root, policy);
    let start = |id: &str, script: &str| {
        spawn_exec_helper(
            Path::new(HELPER),
            &spec(root, id, "/workspace", script, policy),
        )
        .unwrap()
    };
    let mut exit = start("exit", "exit 78");
    assert_eq!(
        exit.wait_for_startup().await.unwrap(),
        ExecStartupOutcome::TargetExecSucceeded
    );
    assert_eq!(exit.child.wait().await.unwrap().code(), Some(78));
    let mut signaled = start("kill", "exec sleep 10");
    assert_eq!(
        signaled.wait_for_startup().await.unwrap(),
        ExecStartupOutcome::TargetExecSucceeded
    );
    let monitor = signaled.child.id().unwrap();
    let children = fs::read_to_string(format!("/proc/{monitor}/task/{monitor}/children")).unwrap();
    let pid1 = children.trim().parse::<i32>().unwrap();
    // A PID namespace's init ignores SIGKILL sent from inside that namespace.
    assert_eq!(unsafe { libc::kill(pid1, libc::SIGKILL) }, 0);
    assert_eq!(
        signaled.child.wait().await.unwrap().signal(),
        Some(libc::SIGKILL)
    );
    let replaced = spec(root, "replaced", "/workspace", "true", policy);
    let jail = root.join(".runtime-jails/workspace/replaced");
    fs::remove_dir(&jail).unwrap();
    symlink(root.join("other"), &jail).unwrap();
    let mut failed = spawn_exec_helper(Path::new(HELPER), &replaced).unwrap();
    assert_eq!(
        failed.wait_for_startup().await.unwrap(),
        ExecStartupOutcome::HelperFailed(ExecStatusRecord {
            stage: ExecInitStage::MountRoot
        })
    );
    assert_eq!(failed.child.wait().await.unwrap().code(), Some(78));
    assert_eq!(fs::read(root.join("other/secret")).unwrap(), b"secret");
}
