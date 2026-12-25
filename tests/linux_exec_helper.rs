#[cfg(target_os = "linux")]
mod linux_exec_helper {
    use agent_runtime::exec::{
        COMMAND_CONTROL_FD, EXEC_CONFIG_FD, EXEC_STATUS_FD, ExecInitStage, ExecSpec,
        ExecStartupOutcome, ExecStatusRecord, RlimitSpec, install_exec_fds, spawn_exec_helper,
    };
    use std::{
        io,
        mem::MaybeUninit,
        panic::{AssertUnwindSafe, catch_unwind},
        path::PathBuf,
        time::Duration,
    };

    const CONFIG_SENTINEL: &[u8] = b"config-sentinel";
    const CONTROL_NONCE: &[u8] = b"control-nonce";

    pub(super) fn scenario_exec_fd_layouts_preserve_config_control_status() {
        for layout in [
            (3, 4, 5),
            (3, 5, 4),
            (4, 3, 5),
            (4, 5, 3),
            (5, 3, 4),
            (5, 4, 3),
            (3, 8, 9),
            (8, 4, 9),
            (8, 9, 5),
            (8, 9, 10),
        ] {
            run_child(move || verify_layout(layout));
        }
    }

    pub(super) async fn scenario_each_three_fd_mapping_stage_failure_aborts_and_latches() {
        run_child(|| {
            close_range_for_fixture();
            let mut pipe = [-1; 2];
            assert_eq!(
                unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC) },
                0
            );
            assert_eq!(
                unsafe {
                    libc::write(
                        pipe[1],
                        CONFIG_SENTINEL.as_ptr().cast(),
                        CONFIG_SENTINEL.len(),
                    )
                },
                CONFIG_SENTINEL.len() as isize
            );
            unsafe {
                libc::close(pipe[1]);
            }
            let result = unsafe { install_exec_fds(pipe[0], 1_000_000, 1_000_001) };
            assert!(result.is_err());
            for fd in 3..64 {
                assert_fd_closed(fd);
            }
        });
    }

    #[tokio::test]
    async fn helper_distinguishes_target_exit_one_from_failed_exec_after_ready() {
        let fixture = tempfile::tempdir().unwrap();
        let cgroup_procs = fixture.path().join("cgroup.procs");
        std::fs::write(&cgroup_procs, b"").unwrap();
        let mut spec = ExecSpec {
            cgroup_procs,
            program: PathBuf::from("/bin/false"),
            args: Vec::new(),
            cwd: fixture.path().to_path_buf(),
            env: Vec::new(),
            sandbox: Default::default(),
            rlimits: RlimitSpec::approved_defaults(),
        };

        let mut spawned = spawn_exec_helper(
            PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec")).as_path(),
            &spec,
        )
        .unwrap();
        assert_eq!(
            spawned
                .await_startup_status(Duration::from_secs(1))
                .await
                .unwrap(),
            ExecStartupOutcome::TargetExecSucceeded
        );
        let status = spawned.child.wait().await.unwrap();
        assert_eq!(status.code(), Some(1));

        spec.program = fixture.path().join("missing");
        let mut spawned = spawn_exec_helper(
            PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec")).as_path(),
            &spec,
        )
        .unwrap();
        assert_eq!(
            spawned
                .await_startup_status(Duration::from_secs(1))
                .await
                .unwrap(),
            ExecStartupOutcome::HelperFailed(ExecStatusRecord {
                stage: ExecInitStage::TargetExec,
                errno: libc::ENOENT as u8,
            })
        );
        let output = spawned.child.wait_with_output().await.unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("TargetExec"), "{stderr}");
        assert!(stderr.contains("No such file or directory"), "{stderr}");
    }

    #[tokio::test]
    async fn missing_working_directory_has_its_own_stage() {
        let fixture = tempfile::tempdir().unwrap();
        let cgroup_procs = fixture.path().join("cgroup.procs");
        std::fs::write(&cgroup_procs, b"").unwrap();
        let spec = ExecSpec {
            cgroup_procs: cgroup_procs.clone(),
            program: PathBuf::from("/bin/true"),
            args: Vec::new(),
            cwd: fixture.path().join("missing"),
            env: Vec::new(),
            sandbox: Default::default(),
            rlimits: RlimitSpec::approved_defaults(),
        };
        let mut spawned = spawn_exec_helper(
            PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec")).as_path(),
            &spec,
        )
        .unwrap();
        let pid = spawned.child.id().unwrap();
        assert_eq!(
            spawned
                .await_startup_status(Duration::from_secs(1))
                .await
                .unwrap(),
            ExecStartupOutcome::HelperFailed(ExecStatusRecord {
                stage: ExecInitStage::WorkingDirectory,
                errno: libc::ENOENT as u8,
            })
        );
        // The helper joined the cgroup before it did anything else.
        assert_eq!(
            std::fs::read_to_string(cgroup_procs).unwrap(),
            pid.to_string()
        );
        spawned.child.wait().await.unwrap();
    }

    #[tokio::test]
    async fn helper_delivers_literal_application_env_only_to_target() {
        let host_sentinel = ["HOME", "USER", "LOGNAME", "LANG", "TERM"]
            .into_iter()
            .find(|name| std::env::var_os(name).is_some())
            .expect("fixture needs a host environment sentinel");
        let fixture = tempfile::tempdir().unwrap();
        let cgroup_procs = fixture.path().join("cgroup.procs");
        std::fs::write(&cgroup_procs, b"").unwrap();
        let spec = ExecSpec {
            cgroup_procs,
            program: PathBuf::from("/bin/bash"),
            args: vec![
                "-c".to_string(),
                format!(
                    "test \"$APP_LITERAL\" = 'fixture-$HOME-$(false)' && test -z \"${{{host_sentinel}+x}}\" && test \"$AGENT_FETCH_CONTROL_FD\" = 4"
                ),
            ],
            cwd: fixture.path().to_path_buf(),
            env: vec![
                ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                ("AGENT_FETCH_CONTROL_FD".to_string(), "4".to_string()),
                (
                    "APP_LITERAL".to_string(),
                    "fixture-$HOME-$(false)".to_string(),
                ),
            ],
            sandbox: Default::default(),
            rlimits: RlimitSpec::approved_defaults(),
        };
        let mut spawned = spawn_exec_helper(
            PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec")).as_path(),
            &spec,
        )
        .unwrap();
        assert_eq!(
            spawned
                .await_startup_status(Duration::from_secs(1))
                .await
                .unwrap(),
            ExecStartupOutcome::TargetExecSucceeded
        );
        assert_eq!(spawned.child.wait().await.unwrap().code(), Some(0));
    }

    #[test]
    fn helper_rejects_forbidden_env_before_target_spawn() {
        let fixture = tempfile::tempdir().unwrap();
        let spec = ExecSpec {
            cgroup_procs: fixture.path().join("cgroup.procs"),
            program: PathBuf::from("/bin/true"),
            args: Vec::new(),
            cwd: fixture.path().to_path_buf(),
            env: vec![("LD_PRELOAD".to_string(), "fixture-private".to_string())],
            sandbox: Default::default(),
            rlimits: RlimitSpec::approved_defaults(),
        };
        let error = match spawn_exec_helper(
            PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec")).as_path(),
            &spec,
        ) {
            Ok(_) => panic!("forbidden environment unexpectedly spawned"),
            Err(error) => error,
        };
        assert!(!error.to_string().contains("fixture-private"));
    }

    #[tokio::test]
    async fn helper_enforces_exact_complete_exec_spec_budget() {
        let fixture = tempfile::tempdir().unwrap();
        let cgroup_procs = fixture.path().join("cgroup.procs");
        std::fs::write(&cgroup_procs, b"").unwrap();
        let mut spec = ExecSpec {
            cgroup_procs,
            program: PathBuf::from("/bin/true"),
            // Several, because the kernel limits each of them.
            args: vec!["x".repeat(100_000); 5],
            cwd: fixture.path().to_path_buf(),
            env: vec![("APP_LITERAL".to_string(), "fixture-private".to_string())],
            sandbox: Default::default(),
            rlimits: RlimitSpec::approved_defaults(),
        };
        let missing = 524_288 - serde_json::to_vec(&spec).unwrap().len();
        spec.args[0].push_str(&"x".repeat(missing));
        assert_eq!(serde_json::to_vec(&spec).unwrap().len(), 524_288);
        let binary = PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec"));
        let mut spawned = spawn_exec_helper(&binary, &spec).unwrap();
        assert_eq!(
            spawned
                .await_startup_status(Duration::from_secs(1))
                .await
                .unwrap(),
            ExecStartupOutcome::TargetExecSucceeded
        );
        assert_eq!(spawned.child.wait().await.unwrap().code(), Some(0));

        spec.args[0].push('x');
        let error = match spawn_exec_helper(&binary, &spec) {
            Ok(_) => panic!("oversized exec spec unexpectedly spawned"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("524288 bytes"), "{error}");
    }
    #[tokio::test]
    async fn helper_closes_non_cloexec_fd_above_lowered_nofile() {
        struct FdGuard(i32);

        impl Drop for FdGuard {
            fn drop(&mut self) {
                unsafe {
                    libc::close(self.0);
                }
            }
        }

        let fixture = tempfile::tempdir().unwrap();
        let cgroup_procs = fixture.path().join("cgroup.procs");
        std::fs::write(&cgroup_procs, b"").unwrap();
        let source_fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert_ne!(
            source_fd,
            -1,
            "open /dev/null failed: {}",
            io::Error::last_os_error()
        );
        let inherited_fd = unsafe { libc::fcntl(source_fd, libc::F_DUPFD, 300) };
        assert_eq!(unsafe { libc::close(source_fd) }, 0);
        assert_eq!(inherited_fd, 300, "fixture fd 300 was already in use");
        let _inherited_fd = FdGuard(inherited_fd);
        let flags = unsafe { libc::fcntl(inherited_fd, libc::F_GETFD) };
        assert_ne!(
            flags,
            -1,
            "read fd 300 flags failed: {}",
            io::Error::last_os_error()
        );
        assert_eq!(
            unsafe { libc::fcntl(inherited_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) },
            0,
            "clear FD_CLOEXEC on fd 300 failed: {}",
            io::Error::last_os_error()
        );
        let spec = ExecSpec {
            cgroup_procs,
            program: PathBuf::from("/bin/bash"),
            args: vec!["-c".to_string(), "test ! -e /proc/self/fd/300".to_string()],
            cwd: fixture.path().to_path_buf(),
            env: vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
            sandbox: Default::default(),
            rlimits: RlimitSpec::approved_defaults(),
        };

        let mut spawned = spawn_exec_helper(
            PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec")).as_path(),
            &spec,
        )
        .unwrap();
        assert_eq!(
            spawned
                .await_startup_status(Duration::from_secs(1))
                .await
                .unwrap(),
            ExecStartupOutcome::TargetExecSucceeded
        );
        assert_eq!(spawned.child.wait().await.unwrap().code(), Some(0));
    }

    fn verify_layout((config_target, control_target, status_target): (i32, i32, i32)) {
        close_range_for_fixture();
        let mut config_pipe = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(config_pipe.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        assert_eq!(
            unsafe {
                libc::write(
                    config_pipe[1],
                    CONFIG_SENTINEL.as_ptr().cast(),
                    CONFIG_SENTINEL.len(),
                )
            },
            CONFIG_SENTINEL.len() as isize
        );

        let mut control_pair = [-1; 2];
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                    0,
                    control_pair.as_mut_ptr(),
                )
            },
            0
        );
        assert_eq!(
            unsafe {
                libc::send(
                    control_pair[0],
                    CONTROL_NONCE.as_ptr().cast(),
                    CONTROL_NONCE.len(),
                    0,
                )
            },
            CONTROL_NONCE.len() as isize
        );

        let config_safe = unsafe { libc::fcntl(config_pipe[0], libc::F_DUPFD_CLOEXEC, 16) };
        let control_safe = unsafe { libc::fcntl(control_pair[1], libc::F_DUPFD_CLOEXEC, 16) };
        let mut status_pipe = [-1; 2];
        assert_eq!(
            unsafe { libc::pipe2(status_pipe.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        let status_peer = unsafe { libc::fcntl(status_pipe[0], libc::F_DUPFD_CLOEXEC, 64) };
        let status_safe = unsafe { libc::fcntl(status_pipe[1], libc::F_DUPFD_CLOEXEC, 16) };
        assert!(
            status_peer >= 64
                && config_safe >= 16
                && control_safe >= 16
                && status_safe >= 16
                && config_safe != control_safe
                && config_safe != status_safe
                && control_safe != status_safe
        );
        assert_eq!(unsafe { libc::close(status_pipe[0]) }, 0);
        assert_eq!(
            unsafe { libc::dup2(config_safe, config_target) },
            config_target
        );
        assert_eq!(
            unsafe { libc::dup2(control_safe, control_target) },
            control_target
        );
        assert_eq!(
            unsafe { libc::dup2(status_safe, status_target) },
            status_target
        );
        for fd in 3..64 {
            if fd != config_target && fd != control_target && fd != status_target {
                unsafe {
                    libc::close(fd);
                }
            }
        }

        unsafe { install_exec_fds(config_target, control_target, status_target) }.unwrap();
        let mut config = [0_u8; CONFIG_SENTINEL.len()];
        assert_eq!(
            unsafe { libc::read(EXEC_CONFIG_FD, config.as_mut_ptr().cast(), config.len(),) },
            config.len() as isize
        );
        assert_eq!(&config, CONFIG_SENTINEL);

        let mut nonce = [0_u8; CONTROL_NONCE.len()];
        assert_eq!(
            unsafe {
                libc::recv(
                    COMMAND_CONTROL_FD,
                    nonce.as_mut_ptr().cast(),
                    nonce.len(),
                    0,
                )
            },
            nonce.len() as isize
        );
        assert_eq!(&nonce, CONTROL_NONCE);
        let status_nonce = b"status-nonce";
        assert_eq!(
            unsafe {
                libc::write(
                    EXEC_STATUS_FD,
                    status_nonce.as_ptr().cast(),
                    status_nonce.len(),
                )
            },
            status_nonce.len() as isize
        );
        let mut observed_status = [0_u8; 12];
        assert_eq!(
            unsafe {
                libc::read(
                    status_peer,
                    observed_status.as_mut_ptr().cast(),
                    observed_status.len(),
                )
            },
            observed_status.len() as isize
        );
        assert_eq!(&observed_status, status_nonce);
        assert_eq!(unsafe { libc::close(status_peer) }, 0);
        for fd in [EXEC_CONFIG_FD, COMMAND_CONTROL_FD, EXEC_STATUS_FD] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert!(flags >= 0);
            assert_eq!(flags & libc::FD_CLOEXEC, 0);
        }
        for fd in 6..64 {
            assert_fd_closed(fd);
        }
    }

    fn close_range_for_fixture() {
        for fd in 3..64 {
            unsafe {
                libc::close(fd);
            }
        }
    }

    fn assert_fd_closed(fd: i32) {
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);
        assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
    }

    fn run_child(test: impl FnOnce() + Send + 'static) {
        let child = unsafe { libc::fork() };
        assert!(child >= 0, "fork failed: {}", io::Error::last_os_error());
        if child == 0 {
            let code = if catch_unwind(AssertUnwindSafe(test)).is_ok() {
                0
            } else {
                101
            };
            unsafe { libc::_exit(code) };
        }
        let mut status = MaybeUninit::<i32>::uninit();
        assert_eq!(
            unsafe { libc::waitpid(child, status.as_mut_ptr(), 0) },
            child
        );
        let status = unsafe { status.assume_init() };
        assert!(libc::WIFEXITED(status));
        assert_eq!(libc::WEXITSTATUS(status), 0);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn c7_exec_fd_layouts_preserve_config_control_status() {
    linux_exec_helper::scenario_exec_fd_layouts_preserve_config_control_status();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn c7_each_three_fd_mapping_stage_failure_aborts_and_latches() {
    linux_exec_helper::scenario_each_three_fd_mapping_stage_failure_aborts_and_latches().await;
}
