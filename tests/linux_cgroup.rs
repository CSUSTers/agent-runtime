#[cfg(target_os = "linux")]
#[path = "support/sandbox.rs"]
mod sandbox;

#[cfg(target_os = "linux")]
mod real_cgroup {
    use agent_runtime::{
        AppState, RuntimeAuth,
        cgroup::{CgroupConfig, CgroupManager, CommandIdentity, CommandLimits},
        config::{ConfiguredSandboxMode, LandlockPolicy},
        exec::{CommandSupervisor, ExecTarget, RlimitSpec, SupervisorError, Termination},
        resolve_sandbox,
        runtime_fetch_proxy::RuntimeFetchProxy,
        sandbox::namespace::probe_sandbox,
        self_check::{RecoverySchedule, check_at_startup, maintain},
        skills::FrozenSkillSnapshot,
        trace::JsonlTraceSink,
        workspace_budget::WorkspaceBudget,
    };
    use std::{
        env,
        path::{Path, PathBuf},
        process::Command,
        time::Duration,
    };

    mod delegated;
    mod fetch;
    mod full_disk;
    mod proot;
    mod read_only_mount;
    mod shortage;
    mod usage;

    fn cgroup_root() -> PathBuf {
        env::var_os("AGENT_RUNTIME_TEST_CGROUP_ROOT")
            .expect("AGENT_RUNTIME_TEST_CGROUP_ROOT must name a delegated cgroup v2 subtree")
            .into()
    }

    /// Runs a test again in a new process with its own mounts, which the shell script `mounts`
    /// changes. The variable has `path` as its value there and does not exist otherwise.
    fn run_with_own_mounts(test: &str, mounts: &str, variable: &str, path: &Path) {
        let script = format!("{mounts} && exec \"$0\" \"$@\"");
        let output = Command::new("unshare")
            .args(["--user", "--map-root-user", "--mount", "sh", "-c", &script])
            .arg(env::current_exe().unwrap())
            .args(["--exact", test, "--ignored"])
            .env(variable, path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{text}{errors}");
        assert!(text.contains("1 passed"), "{text}");
    }

    #[tokio::test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    async fn first_untrusted_instruction_is_already_in_command_cgroup() {
        let root = cgroup_root();
        let helper = PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec"));
        let timeout = Duration::from_secs(5);
        let limits = CommandLimits::approved_defaults();
        let supervisor = CommandSupervisor::production(
            CgroupConfig {
                root: root.clone(),
                limits,
            },
            helper,
        )
        .unwrap();
        supervisor.recover_stale().await.unwrap();
        let identity = CommandIdentity::new("probe", "first-instruction", "membership");
        let cgroup_name = identity.cgroup_name();
        let target = ExecTarget {
            program: PathBuf::from("bash"),
            args: vec![
                "-lc".to_string(),
                "cat /proc/self/cgroup; cat /sys/fs/cgroup$(awk -F: '$1==\"0\" {print $3}' /proc/self/cgroup)/{pids.max,memory.max,memory.swap.max,memory.oom.group,cpu.max}"
                    .to_string(),
            ],
            cwd: env::current_dir().unwrap(),
        };

        let output = supervisor
            .start_command(
                identity,
                target,
                vec![
                    ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                    ("HOME".to_string(), "/tmp".to_string()),
                ],
                timeout,
                12_000,
                None,
            )
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();

        let (membership, values) = output.stdout.split_once('\n').unwrap();
        assert!(membership.ends_with(&cgroup_name), "{membership}");
        assert_eq!(values, "64\n268435456\n0\n1\n100000 100000\n");
        assert_eq!(output.cgroup_name, cgroup_name);
        assert!(!root.join(cgroup_name).exists());
    }

    #[tokio::test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    async fn cpu_budget_kills_and_removes_the_entire_command_cgroup() {
        let root = cgroup_root();
        let helper = PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec"));
        let mut limits = CommandLimits::approved_defaults();
        limits.cpu_budget = Duration::from_millis(100);
        let supervisor = CommandSupervisor::production(
            CgroupConfig {
                root: root.clone(),
                limits,
            },
            helper,
        )
        .unwrap();
        let identity = CommandIdentity::new("probe", "cpu-budget", "busy-loop");
        let cgroup_name = identity.cgroup_name();
        let target = ExecTarget {
            program: PathBuf::from("bash"),
            args: vec![
                "-lc".to_string(),
                "echo before; while :; do :; done".to_string(),
            ],
            cwd: env::current_dir().unwrap(),
        };

        let output = supervisor
            .start_command(
                identity,
                target,
                vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
                Duration::from_secs(5),
                12_000,
                None,
            )
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();

        assert_eq!(output.termination, Termination::CpuBudget);
        assert!(output.usage.cpu_ms.unwrap() >= 100, "{output:?}");
        assert_eq!(output.stdout, "before\n");
        assert!(!root.join(cgroup_name).exists());
    }

    /// A dead process stays in /proc until its new parent has noticed.
    async fn wait_until_gone(pid: &str) {
        assert!(!pid.is_empty());
        let start = std::time::Instant::now();
        while Path::new("/proc").join(pid).exists() {
            assert!(start.elapsed() < Duration::from_secs(5), "{pid} is alive");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn supervisor(root: &Path, helper: PathBuf) -> CommandSupervisor {
        let config = CgroupConfig {
            root: root.to_path_buf(),
            limits: CommandLimits::approved_defaults(),
        };
        CommandSupervisor::production(config, helper).unwrap()
    }

    #[tokio::test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    async fn background_processes_end_with_the_command() {
        let root = cgroup_root();
        let supervisor = supervisor(&root, env!("CARGO_BIN_EXE_agent-runtime-exec").into());
        let identity = CommandIdentity::new("probe", "background", "command");
        let cgroup = root.join(identity.cgroup_name());
        let target = ExecTarget {
            program: "bash".into(),
            args: vec!["-c".into(), "sleep 1000 & echo $!".into()],
            cwd: "/".into(),
        };

        let command = supervisor
            .start_command(
                identity,
                target,
                vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
                Duration::from_secs(5),
                1024,
                None,
            )
            .await
            .unwrap();
        let output = tokio::time::timeout(Duration::from_secs(30), command.wait())
            .await
            .expect("the command waits for its background process")
            .unwrap();

        wait_until_gone(output.stdout.trim()).await;
        assert!(!cgroup.exists());
    }

    #[tokio::test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    async fn timeout_before_the_launcher_joined_the_cgroup_leaves_no_process() {
        let root = cgroup_root();
        let fixture = tempfile::tempdir().unwrap();
        let identity = CommandIdentity::new("probe", "slow-launcher", "command");
        let cgroup = root.join(identity.cgroup_name());
        let started = fixture.path().join("command");
        let helper = fixture.path().join("launcher");
        let script = format!(
            "#!/bin/sh\nsleep 0.3\necho $$ > {}/cgroup.procs\nsleep 1000 &\necho $! > {}\nwait\n",
            cgroup.display(),
            started.display()
        );
        crate::sandbox::write_script(&helper, &script);

        let output = supervisor(&root, helper)
            .start_command(
                identity,
                ExecTarget {
                    program: "/bin/true".into(),
                    args: Vec::new(),
                    cwd: "/".into(),
                },
                Vec::new(),
                Duration::from_millis(100),
                1024,
                None,
            )
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();

        assert_eq!(output.termination, Termination::Timeout);
        assert!(!cgroup.exists());
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!started.exists());
    }

    #[tokio::test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    async fn problem_of_the_request_ends_only_this_command() {
        let root = cgroup_root();
        let supervisor = supervisor(&root, env!("CARGO_BIN_EXE_agent-runtime-exec").into());
        let mut errors = Vec::new();
        for (program, cwd) in [
            ("/bin/true", "/removed-by-another-command"),
            ("/missing-program", "/"),
        ] {
            let command = supervisor.start_command(
                CommandIdentity::new("probe", "request-problem", program),
                ExecTarget {
                    program: program.into(),
                    args: Vec::new(),
                    cwd: cwd.into(),
                },
                Vec::new(),
                Duration::from_secs(5),
                1024,
                None,
            );
            errors.push(command.await.unwrap().wait().await.unwrap_err());
        }

        assert!(
            matches!(errors[0], SupervisorError::WorkingDirectory(_)),
            "{errors:?}"
        );
        // The details that the launcher wrote.
        let detail = errors[1].to_string();
        assert!(detail.contains("execute /missing-program"), "{detail}");
        assert!(supervisor.health().is_ready());
    }

    /// The memory limits count for the command and for all commands together.
    #[tokio::test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    async fn command_that_runs_out_of_memory_says_so() {
        let mut supervisor = supervisor(
            &cgroup_root(),
            env!("CARGO_BIN_EXE_agent-runtime-exec").into(),
        );
        // `tail` keeps all of it in memory until `reader` reads.
        let use_memory = |supervisor: &CommandSupervisor, name: &str, mib: u64, reader: &str| {
            let command = format!(
                "echo before; head -c {mib}M /dev/zero | tail -c {mib}M | {{ {reader}; }}; echo after"
            );
            let supervisor = supervisor.clone();
            let identity = CommandIdentity::new("probe", "memory", name);
            async move {
                let target = ExecTarget {
                    program: "bash".into(),
                    args: vec!["-c".into(), command],
                    cwd: "/".into(),
                };
                let environment = vec![("PATH".to_string(), "/usr/bin:/bin".to_string())];
                let timeout = Duration::from_secs(30);
                supervisor
                    .start_command(identity, target, environment, timeout, 1024, None)
                    .await
                    .unwrap()
                    .wait()
                    .await
                    .unwrap()
            }
        };

        let output = use_memory(&supervisor, "one", 400, "wc -c").await;
        assert_eq!(output.termination, Termination::OutOfMemory);
        assert!(output.usage.memory_peak_bytes.unwrap() > 200 << 20);
        assert_eq!(output.stdout, "before\n");

        // Each of them stays below its own limit, but not all together below that of the parent.
        let limits = CommandLimits {
            memory_max_bytes: 900 * 1024 * 1024,
            ..CommandLimits::approved_defaults()
        };
        let config = CgroupConfig {
            root: cgroup_root(),
            limits,
        };
        let helper = env!("CARGO_BIN_EXE_agent-runtime-exec").into();
        supervisor = CommandSupervisor::production(config, helper).unwrap();
        // The smaller one has all of its memory and waits when the larger one starts. If both still
        // needed more, the kernel could kill both.
        let fixture = tempfile::tempdir().unwrap();
        let (ready, go) = (fixture.path().join("ready"), fixture.path().join("go"));
        let reader = format!(
            "mkfifo {go}; head -c 1 > /dev/null; touch {ready}; read -r _ < {go}; wc -c",
            go = go.display(),
            ready = ready.display(),
        );
        let larger = async {
            let start = std::time::Instant::now();
            while !ready.exists() {
                assert!(
                    start.elapsed() < Duration::from_secs(20),
                    "it has no memory"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let output = use_memory(&supervisor, "larger", 800, "wc -c").await;
            tokio::fs::write(&go, "\n").await.unwrap();
            output
        };
        let (smaller, larger) =
            tokio::join!(use_memory(&supervisor, "smaller", 350, &reader), larger);
        assert_eq!(larger.termination, Termination::OutOfMemory);
        assert_eq!(smaller.termination, Termination::Exited(0));
        assert!(supervisor.health().is_ready());
    }

    async fn runtime_state(workspace: &Path, supervisor: CommandSupervisor) -> AppState {
        let workspace_budget = WorkspaceBudget::new(workspace, 1024 * 1024).unwrap();
        let helper = Path::new(env!("CARGO_BIN_EXE_agent-runtime-exec"));
        let probe = probe_sandbox(workspace, helper).await;
        let mode = ConfiguredSandboxMode::Namespace;
        AppState {
            workspace_root: workspace.to_path_buf(),
            skills_root: None,
            skill_snapshot: FrozenSkillSnapshot::empty(),
            auth: RuntimeAuth::Disabled,
            max_output_chars: 1024,
            max_json_body_bytes: 1024,
            command_timeout: Duration::from_secs(10),
            trace_sink: JsonlTraceSink::disabled(),
            bash_sandbox: resolve_sandbox(mode, LandlockPolicy::Auto, probe).unwrap(),
            bash_health: supervisor.health(),
            command_supervisor: Some(supervisor),
            late_bash: Default::default(),
            capabilities: Default::default(),
            programs: Default::default(),
            fetch_proxy: RuntimeFetchProxy::disabled(workspace_budget.clone()),
            require_fetch_for_readiness: false,
            workspace_budget,
            namespace_gate: Default::default(),
            read_bytes_max_bytes: 1024,
            transfer_idle_timeout: Duration::from_secs(60),
            shutdown: Default::default(),
            trash: Default::default(),
            admin_token: None,
            last_use: Default::default(),
            background_tasks: Default::default(),
            execs: Default::default(),
            metrics: Default::default(),
        }
    }

    async fn post(
        app: &axum::Router,
        path: &str,
        mut body: serde_json::Value,
    ) -> serde_json::Value {
        use tower::ServiceExt as _;

        body["namespace"] = "ns".into();
        body["run_id"] = "run".into();
        let request = http::Request::post(path)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX);
        serde_json::from_slice(&body.await.unwrap()).unwrap()
    }

    #[test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    fn background_command_lives_until_its_end_and_leaves_nothing() {
        use serde_json::json;

        let root = cgroup_root();
        let commands = || {
            let entries = std::fs::read_dir(&root).unwrap();
            let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
            names.filter(|name| name.starts_with("cmd-")).count()
        };
        // The kernel kills the monitor of a sandbox when the thread that started it ends. The
        // threads for blocking work end soon here, but not before the monitor has asked for that.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .thread_keep_alive(Duration::from_millis(200))
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let workspace = tempfile::tempdir().unwrap();
            let supervisor = supervisor(&root, env!("CARGO_BIN_EXE_agent-runtime-exec").into());
            let state = runtime_state(workspace.path(), supervisor).await;
            let app = agent_runtime::app(state);

            let command = "echo $$; sleep 1000 & read line; echo \"got $line\"; exit 3";
            let exec = post(&app, "/v1/exec", json!({"command": command, "stdin": true})).await;
            let id = &exec["exec_id"];
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(commands(), 1);
            let input = json!({"exec_id": id, "data": "text\n"});
            assert_eq!(
                post(&app, "/v1/exec/stdin", input).await["bytes_written"],
                5
            );
            let mut output = json!({});
            while output["state"] != "exited" {
                let read = json!({"exec_id": id, "wait_ms": 10_000});
                output = post(&app, "/v1/exec/output", read).await;
            }
            // The background process does not matter, and the exit code is that of bash.
            assert_eq!(output["exit_code"], 3, "{output}");
            let chunks = output["chunks"].as_array().unwrap().iter();
            let text = chunks.map(|chunk| chunk["data"].as_str().unwrap());
            assert_eq!(text.collect::<String>(), "1\ngot text\n");
            assert_eq!(commands(), 0);

            let command = "trap \"\" TERM; setsid sleep 1000 & sleep 1000";
            let exec = post(&app, "/v1/exec", json!({ "command": command })).await;
            assert_eq!(commands(), 1);
            let stop = json!({"exec_id": exec["exec_id"]});
            let status = post(&app, "/v1/exec/stop", stop).await;
            assert_eq!(status["termination"], "stopped", "{status}");
            assert_eq!(commands(), 0);
            let jails = std::fs::read_dir(workspace.path().join(".runtime-jails")).unwrap();
            for jail in jails {
                let left = std::fs::read_dir(jail.unwrap().path()).unwrap().count();
                assert_eq!(left, 0);
            }
        });
    }

    #[tokio::test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    async fn self_check_finds_limits_that_no_command_can_use() {
        let root = cgroup_root();
        let helper = PathBuf::from(env!("CARGO_BIN_EXE_agent-runtime-exec"));
        let too_many_files = RlimitSpec {
            nofile: 1 << 40,
            ..RlimitSpec::approved_defaults()
        };
        let short_period = CommandLimits {
            cpu_quota_us: 500,
            cpu_period_us: 500,
            ..CommandLimits::approved_defaults()
        };
        for (limits, rlimits, expected) in [
            (
                CommandLimits::approved_defaults(),
                RlimitSpec::approved_defaults(),
                None,
            ),
            (
                CommandLimits::approved_defaults(),
                too_many_files,
                Some("RLIMIT_NOFILE"),
            ),
            (
                short_period,
                RlimitSpec::approved_defaults(),
                Some("cpu.max"),
            ),
        ] {
            let config = CgroupConfig {
                root: root.clone(),
                limits,
            };
            let supervisor =
                CommandSupervisor::production_with_rlimits(config, rlimits, helper.clone())
                    .unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let state = runtime_state(workspace.path(), supervisor).await;

            check_at_startup(&state).await;

            let reason = state.bash_health.reason();
            match expected {
                None => assert_eq!(reason, ""),
                Some(expected) => assert!(reason.contains(expected), "{reason}"),
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    async fn bash_recovers_when_the_environment_works_again() {
        let workspace = tempfile::tempdir().unwrap();
        let fixture = tempfile::tempdir().unwrap();
        let helper = fixture.path().join("helper");
        let hidden = fixture.path().join("hidden");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_agent-runtime-exec"), &helper).unwrap();
        let supervisor = supervisor(&cgroup_root(), helper.clone());
        let state = runtime_state(workspace.path(), supervisor.clone()).await;
        check_at_startup(&state).await;
        let health = state.bash_health.clone();
        assert!(health.is_ready(), "{}", health.reason());
        let schedule = RecoverySchedule {
            first_delay: Duration::from_millis(50),
            max_delay: Duration::from_millis(50),
            max_attempts: 0,
        };
        let maintenance = tokio::spawn(maintain(state, schedule));

        std::fs::rename(&helper, &hidden).unwrap();
        let started = supervisor
            .start_command(
                CommandIdentity::new("probe", "recovery", "command"),
                ExecTarget {
                    program: "/bin/true".into(),
                    args: Vec::new(),
                    cwd: "/".into(),
                },
                Vec::new(),
                Duration::from_secs(5),
                1024,
                None,
            )
            .await;
        assert!(started.is_err());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!health.is_ready());

        std::fs::rename(&hidden, &helper).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while !health.is_ready() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{}", health.reason()));
        maintenance.abort();
    }

    /// All cores of the parent count for the budget, so two busy processes may run for the whole
    /// timeout.
    #[tokio::test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    async fn command_with_two_cores_runs_until_its_timeout() {
        let config = agent_runtime::config::RuntimeConfig::from_env(|name| {
            let value = match name {
                "AGENT_RUNTIME_CGROUP_MODE" => "delegated",
                "AGENT_RUNTIME_WORKSPACE_MAX_BYTES" => "1000",
                "AGENT_RUNTIME_TOKEN" => "token",
                "AGENT_RUNTIME_COMMAND_CPU_QUOTA_US" => "200000",
                "AGENT_RUNTIME_COMMAND_TIMEOUT_SECS" => "2",
                _ => return None,
            };
            Some(value.to_string())
        })
        .unwrap();
        let cgroups = CgroupConfig {
            root: cgroup_root(),
            limits: config.command_limits,
        };
        let helper = env!("CARGO_BIN_EXE_agent-runtime-exec").into();
        let supervisor = CommandSupervisor::production(cgroups, helper).unwrap();
        let loops = "while :; do :; done & while :; do :; done";
        let started = std::time::Instant::now();

        let output = supervisor
            .start_command(
                CommandIdentity::new("probe", "two-cores", "command"),
                ExecTarget {
                    program: "bash".into(),
                    args: vec!["-c".into(), loops.into()],
                    cwd: "/".into(),
                },
                vec![("PATH".to_string(), "/usr/bin:/bin".to_string())],
                config.command_timeout,
                1024,
                None,
            )
            .await
            .unwrap()
            .wait()
            .await
            .unwrap();

        assert_eq!(output.termination, Termination::Timeout);
        assert!(started.elapsed() >= Duration::from_secs(2));
    }

    fn request(addr: std::net::SocketAddr, method: &str, path: &str, body: &str) -> String {
        use std::io::{Read as _, Write as _};

        let Ok(mut stream) = std::net::TcpStream::connect(addr) else {
            return String::new();
        };
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nhost: test\r\nauthorization: Bearer token\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    #[test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    fn delegated_runtime_divides_the_cgroup_it_was_started_in() {
        use std::{fs, os::unix::process::CommandExt as _, process::Command};

        let unit = cgroup_root().join("unit");
        fs::create_dir(&unit).unwrap();
        for (file, limit) in [
            ("pids.max", "200"),
            ("memory.max", "734003200"),
            ("memory.swap.max", "0"),
            ("cpu.max", "100000 100000"),
        ] {
            fs::write(unit.join(file), limit).unwrap();
        }
        let fixture = tempfile::tempdir().unwrap();
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let log = fixture.path().join("log");
        // A second process, like the init of a container.
        let script = "echo $$ > \"$0/cgroup.procs\" && { sleep 1000 & exec \"$1\"; }";
        let mut runtime = Command::new("bash")
            .args(["-c", script])
            .arg(&unit)
            .arg(env!("CARGO_BIN_EXE_agent-runtime"))
            .current_dir(fixture.path())
            .env("AGENT_RUNTIME_ADDR", addr.to_string())
            .env("AGENT_RUNTIME_TOKEN", "token")
            .env("AGENT_RUNTIME_WORKSPACE_MAX_BYTES", "1000000")
            .env("AGENT_RUNTIME_SKILLS_ROOT", "")
            .env("AGENT_RUNTIME_CGROUP_MODE", "delegated")
            .env("AGENT_RUNTIME_BASH_SANDBOX", "namespace")
            .env("AGENT_RUNTIME_COMMAND_MEMORY_MAX_BYTES", "536870912")
            .env("AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE", "1")
            .env("AGENT_RUNTIME_COMMAND_QUEUE_SECS", "0")
            // The default fits a user that runs nothing else. Here other tests count too.
            .env("AGENT_RUNTIME_COMMAND_NPROC", "10000")
            .stdout(fs::File::create(&log).unwrap())
            .process_group(0)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let status = loop {
            let status = request(addr, "GET", "/v1/status", "");
            if !status.is_empty() || std::time::Instant::now() > deadline {
                break status;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let body = r#"{"namespace": "ns", "run_id": "run", "command": "echo $((20 + 22))"}"#;
        let output = request(addr, "POST", "/v1/bash", body);
        let service = fs::read_to_string(unit.join("service/cgroup.procs")).unwrap();
        let commands = |file: &str| fs::read_to_string(unit.join("commands").join(file)).unwrap();
        let (pids, memory) = (commands("pids.max"), commands("memory.max"));
        let capabilities = request(addr, "GET", "/v1/capabilities", "");
        let endless = body.replace("echo", "sleep 1000; echo");
        let exec = request(addr, "POST", "/v1/exec", &endless);
        let refused = request(addr, "POST", "/v1/bash", body);

        Command::new("kill")
            .arg(runtime.id().to_string())
            .status()
            .unwrap();
        let exit = runtime.wait().unwrap();
        fs::write(unit.join("cgroup.kill"), "1").unwrap();
        for directory in [unit.join("service"), unit.join("commands"), unit] {
            while fs::remove_dir(&directory).is_err() {
                assert!(std::time::Instant::now() < deadline, "{directory:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        assert!(status.contains(r#""ok":true"#), "{status}");
        let log = fs::read_to_string(log).unwrap();
        assert!(output.contains(r#""stdout":"42\n""#), "{output}\n{log}");
        assert_eq!(service.lines().count(), 2, "{service}");
        assert_eq!(pids, "168\n");
        // Without 64 MiB for the runtime and 64 MiB for the output of execs.
        assert_eq!(memory, "599785472\n");
        for known in [
            r#""commands":{"max_concurrent":1,"#,
            r#""programs":["bash","#,
        ] {
            assert!(capabilities.contains(known), "{capabilities}");
        }
        assert!(exec.contains(r#""state":"running""#), "{exec}\n{log}");
        assert!(
            refused.contains("limit of running commands (1)"),
            "{refused}"
        );
        assert!(exit.success());
    }

    #[test]
    #[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
    fn failed_limit_write_removes_the_command_cgroup() {
        let root = cgroup_root();
        // cpu.max is written last, and the kernel rejects periods below 1000 us.
        let mut limits = CommandLimits::approved_defaults();
        limits.cpu_period_us = 1;
        let manager = CgroupManager::validate(&root, limits).unwrap();
        let identity = CommandIdentity::new("probe", "half-created", "cpu-max");

        let error = manager.create(&identity).unwrap_err();

        assert!(error.to_string().contains("cpu.max"), "{error}");
        assert!(!root.join(identity.cgroup_name()).exists());
    }
}

#[test]
fn unified_cgroup_parser_accepts_exactly_one_absolute_v2_entry() {
    use agent_runtime::cgroup::parse_unified_cgroup_path;
    assert_eq!(
        parse_unified_cgroup_path("0::/runtime.slice/service\n").unwrap(),
        std::path::PathBuf::from("/runtime.slice/service")
    );
    for invalid in [
        "",
        "1:name=/legacy\n",
        "0::relative\n",
        "0::/ok\n0::/duplicate\n",
        "0::/runtime/../escape\n",
        "0::/runtime\n1:name=/legacy\n",
    ] {
        assert!(parse_unified_cgroup_path(invalid).is_err(), "{invalid:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the deployed aggregate/service/commands cgroup sibling topology"]
fn deployed_runtime_and_commands_are_validated_as_direct_aggregate_children() {
    use agent_runtime::cgroup::{CgroupTopologyConfig, CommandLimits};
    use std::{env, path::PathBuf};
    let topology = CgroupTopologyConfig {
        aggregate_root: PathBuf::from(
            env::var_os("AGENT_RUNTIME_TEST_CGROUP_AGGREGATE_ROOT")
                .expect("AGENT_RUNTIME_TEST_CGROUP_AGGREGATE_ROOT is required"),
        ),
        commands_root: PathBuf::from(
            env::var_os("AGENT_RUNTIME_TEST_CGROUP_ROOT")
                .expect("AGENT_RUNTIME_TEST_CGROUP_ROOT is required"),
        ),
    };
    let limits = CommandLimits::approved_defaults();
    let parent = topology.validate_runtime(&limits, false).unwrap();
    assert_eq!(parent.max_concurrent_commands(&limits), 3);
}
