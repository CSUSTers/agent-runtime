//! What ordinary programs need and get in the namespace sandbox. Everything runs with and without
//! Landlock, because each of them can hide a mistake in the other rules.
#![cfg(target_os = "linux")]

#[path = "support/sandbox.rs"]
mod sandbox;

use agent_runtime::{
    config::LandlockPolicy,
    exec::{
        DotenvMaskKind, DotenvMaskSpec, ExecInitStage, ExecSandboxSpec, ExecSpec,
        ExecStartupOutcome, ExecStatusRecord, NamespaceSandboxSpec, ReadonlyPath, RlimitSpec,
        SpawnedExecHelper, spawn_exec_helper,
    },
    sandbox::namespace::{ensure_anchored_jail_dir, probe_sandbox},
};
use std::{
    fs,
    path::Path,
    process::Output,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::io::AsyncReadExt as _;

const HELPER: &str = env!("CARGO_BIN_EXE_agent-runtime-exec");
const POLICIES: [LandlockPolicy; 2] = [LandlockPolicy::Off, LandlockPolicy::Auto];

struct Sandbox {
    root: tempfile::TempDir,
    commands: AtomicUsize,
    readonly_paths: Vec<ReadonlyPath>,
}

impl Sandbox {
    /// `None` if this system does not allow namespaces.
    fn new() -> Option<Self> {
        if !sandbox::namespace_available() {
            return None;
        }
        let root = tempfile::tempdir().unwrap();
        for directory in ["workspace", "skills"] {
            fs::create_dir(root.path().join(directory)).unwrap();
        }
        fs::write(root.path().join("cgroup.procs"), "").unwrap();
        Some(Self {
            root,
            commands: AtomicUsize::new(0),
            readonly_paths: vec![],
        })
    }

    fn spec(&self, landlock: LandlockPolicy, script: &str) -> ExecSpec {
        let root = self.root.path();
        let id = self.commands.fetch_add(1, Ordering::Relaxed).to_string();
        ensure_anchored_jail_dir(root, "workspace", &id).unwrap();
        ExecSpec {
            sandbox: ExecSandboxSpec::Namespace(NamespaceSandboxSpec {
                workspace_root_host: root.into(),
                namespace_storage_key: "workspace".into(),
                command_id: id,
                workspace_host: root.join("workspace"),
                skills_host: Some(root.join("skills")),
                skills_dotenv_masks: vec![],
                readonly_paths: self.readonly_paths.clone(),
                landlock,
            }),
            cgroup_procs: root.join("cgroup.procs"),
            program: "/bin/bash".into(),
            args: vec!["-c".into(), script.into()],
            cwd: "/workspace".into(),
            env: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("HOME".into(), "/tmp".into()),
            ],
            rlimits: RlimitSpec::approved_defaults(),
        }
    }

    async fn run(&self, landlock: LandlockPolicy, script: &str) -> Output {
        finish(start(&self.spec(landlock, script)).await).await
    }

    /// Runs the script with and without Landlock. It has to end with status 0.
    async fn run_with_every_policy(&self, script: &str) {
        for policy in POLICIES {
            let output = self.run(policy, script).await;
            assert!(output.status.success(), "{policy:?}: {output:?}");
        }
    }
}

async fn start(spec: &ExecSpec) -> SpawnedExecHelper {
    let mut spawned = spawn_exec_helper(Path::new(HELPER), spec).await.unwrap();
    let outcome = spawned.wait_for_startup().await.unwrap();
    if outcome != ExecStartupOutcome::TargetExecSucceeded {
        panic!("{outcome:?}: {:?}", finish(spawned).await);
    }
    spawned
}

/// Returns only when no process of the command holds its output open any more.
async fn finish(spawned: SpawnedExecHelper) -> Output {
    tokio::time::timeout(Duration::from_secs(15), spawned.child.wait_with_output())
        .await
        .expect("the command must end")
        .unwrap()
}

#[tokio::test]
async fn signals_to_the_process_group_stay_in_the_sandbox() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    // The monitor outside would end with SIGTERM. Landlock alone hides that on new kernels.
    for policy in POLICIES {
        for target in ["0", "-1", "-- -1"] {
            let script = format!("trap '' TERM; kill -TERM {target}; exit 3");
            let output = sandbox.run(policy, &script).await;
            assert_eq!(output.status.code(), Some(3), "{policy:?}: {output:?}");
        }
    }
}

#[tokio::test]
async fn sessions_and_process_groups_work() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    sandbox
        .run_with_every_policy(
            r#"set -eu
            errors=$( { setsid --wait true; bash -c 'set -m; sleep 0; true'; } 2>&1 )
            echo "$errors"
            test -z "$errors"
            status=0
            timeout 0.2 bash -c 'sleep 20 & sleep 20' || status=$?
            test "$status" = 124
            for process in /proc/[0-9]*; do
                if [ "$(cat "$process/comm")" = sleep ] && ! grep -q '^State:.Z' "$process/status"
                then exit 9; fi
            done 2>/dev/null
            "#,
        )
        .await;
}

#[tokio::test]
async fn processes_in_their_own_session_end_with_the_command() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    // They hold the output open, so this waits for them.
    sandbox
        .run_with_every_policy("setsid sleep 1000 & exit 0")
        .await;
}

#[tokio::test]
async fn processes_of_a_command_reach_each_other() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    if !sandbox::installed("python3") {
        return;
    }
    fs::write(
        sandbox.root.path().join("workspace/sockets.py"),
        r#"import socket, tempfile
for family, address in [
    (socket.AF_INET, ("127.0.0.1", 0)),
    (socket.AF_INET6, ("::1", 0)),
    (socket.AF_UNIX, tempfile.mktemp(dir="/workspace")),
    (socket.AF_UNIX, tempfile.mktemp(dir="/tmp")),
]:
    if family == socket.AF_INET6 and not open("/proc/net/if_inet6").read():
        continue  # The host has no IPv6.
    with socket.socket(family) as listener, socket.socket(family) as client:
        listener.bind(address)
        listener.listen()
        client.connect(listener.getsockname())
        listener.accept()[0].sendall(b"hello")
        assert client.recv(5) == b"hello"
"#,
    )
    .unwrap();
    sandbox.run_with_every_policy("python3 sockets.py").await;
}

#[tokio::test]
async fn network_of_a_command_ends_at_its_sandbox() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let connect = |address: &str, port| format!("echo hello > /dev/tcp/{address}/{port}");
    for policy in POLICIES {
        // The host and other commands have their own 127.0.0.1.
        let host = sandbox.run(policy, &connect("127.0.0.1", port)).await;
        let stderr = String::from_utf8_lossy(&host.stderr);
        assert!(stderr.contains("Connection refused"), "{stderr}");
        let outside = sandbox.run(policy, &connect("192.0.2.1", 80)).await;
        let stderr = String::from_utf8_lossy(&outside.stderr);
        assert!(stderr.contains("Network is unreachable"), "{stderr}");
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    if !sandbox::installed("python3") {
        return;
    }
    let serve = "exec python3 -c 'import socket, time
listener = socket.create_server((\"127.0.0.1\", 8099))
print(\"listening\", flush=True)
time.sleep(1000)'";
    let mut server = start(&sandbox.spec(LandlockPolicy::Off, serve)).await;
    let mut listening = [0; 10];
    let stdout = server.child.stdout.as_mut().unwrap();
    stdout.read_exact(&mut listening).await.unwrap();
    let other = sandbox
        .run(LandlockPolicy::Off, &connect("127.0.0.1", 8099))
        .await;
    let stderr = String::from_utf8_lossy(&other.stderr);
    assert!(stderr.contains("Connection refused"), "{stderr}");
    // The monitor does not forward SIGKILL.
    let monitor = server.child.id().unwrap();
    let children = fs::read_to_string(format!("/proc/{monitor}/task/{monitor}/children")).unwrap();
    unsafe { libc::kill(children.trim().parse().unwrap(), libc::SIGKILL) };
    finish(server).await;
}

#[tokio::test]
async fn shared_memory_works_and_belongs_to_one_command() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    sandbox
        .run_with_every_policy(
            r#"set -eu
            test -z "$(ls -A /dev/shm)"
            for i in 1 2 3; do head -c 20M /dev/zero > /dev/shm/$i; done
            if error=$(head -c 20M /dev/zero 2>&1 > /dev/shm/4); then exit 9; fi
            echo "$error" | grep -q 'No space left on device'
            "#,
        )
        .await;

    if !sandbox::installed("python3") {
        return;
    }
    fs::write(
        sandbox.root.path().join("workspace/shared.py"),
        r#"import concurrent.futures, multiprocessing
from multiprocessing.shared_memory import SharedMemory

if __name__ == "__main__":
    with multiprocessing.Lock():
        pass
    memory = SharedMemory(create=True, size=1000)
    memory.buf[:5] = b"hello"
    other = SharedMemory(memory.name)
    assert bytes(other.buf[:5]) == b"hello"
    other.close()
    memory.close()
    memory.unlink()
    with concurrent.futures.ProcessPoolExecutor(2) as pool:
        assert list(pool.map(abs, [-1, -2])) == [1, 2]
"#,
    )
    .unwrap();
    sandbox.run_with_every_policy("python3 shared.py").await;
}

#[tokio::test]
async fn scripts_of_skills_can_be_executed_but_not_changed() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    let script = sandbox.root.path().join("skills/run.sh");
    sandbox::write_script(&script, "#!/bin/bash\necho works\n");
    sandbox
        .run_with_every_policy(
            r#"set -eu
            test "$(/skills/run.sh)" = works
            if (echo changed >> /skills/run.sh) 2>/dev/null; then exit 9; fi
            if (echo new > /skills/new.sh) 2>/dev/null; then exit 9; fi
            "#,
        )
        .await;
}

#[tokio::test]
async fn many_dotenv_files_with_long_paths_can_be_hidden() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    let mut spec = sandbox.spec(
        LandlockPolicy::Auto,
        "test $(find /skills -name .env | wc -l) = 256 && test -z \"$(find /skills -name .env -size +0)\"",
    );
    let ExecSandboxSpec::Namespace(namespace) = &mut spec.sandbox else {
        unreachable!()
    };
    let long = format!("{0}/{0}/{0}/{0}", "x".repeat(245));
    for index in 0..256 {
        let directory = format!("{long}/{index:0>10}");
        let mask = format!("{directory}/.env");
        assert!(mask.len() >= 990);
        fs::create_dir_all(sandbox.root.path().join("skills").join(directory)).unwrap();
        fs::write(sandbox.root.path().join("skills").join(&mask), "secret").unwrap();
        namespace.skills_dotenv_masks.push(DotenvMaskSpec {
            relative_path: mask,
            kind: DotenvMaskKind::File,
        });
    }
    let output = finish(start(&spec).await).await;
    assert!(output.status.success(), "{output:?}");
}

/// The operator can change the skills after a command was prepared and before its sandbox is built.
#[tokio::test]
async fn changed_skills_are_not_a_problem_of_the_sandbox() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    let skills = sandbox.root.path().join("skills");
    fs::create_dir(skills.join("directory")).unwrap();
    fs::write(skills.join("file"), "").unwrap();
    std::os::unix::fs::symlink("file", skills.join("link")).unwrap();
    let start_with_mask = async |path: &str, kind: DotenvMaskKind| {
        let mut spec = sandbox.spec(LandlockPolicy::Auto, "true");
        let ExecSandboxSpec::Namespace(namespace) = &mut spec.sandbox else {
            unreachable!()
        };
        namespace.skills_dotenv_masks.push(DotenvMaskSpec {
            relative_path: path.into(),
            kind,
        });
        let mut spawned = spawn_exec_helper(Path::new(HELPER), &spec).await.unwrap();
        let outcome = spawned.wait_for_startup().await.unwrap();
        finish(spawned).await;
        outcome
    };

    for path in ["deleted", "deleted/.env", "directory/deleted/.env"] {
        let outcome = start_with_mask(path, DotenvMaskKind::File).await;
        assert_eq!(outcome, ExecStartupOutcome::TargetExecSucceeded, "{path}");
    }
    // Something else is there now. The next command is prepared for it.
    let temporary = ExecStartupOutcome::HelperFailed(ExecStatusRecord {
        stage: ExecInitStage::MountRoot,
        errno: libc::EAGAIN as u8,
    });
    for (path, kind) in [
        ("directory", DotenvMaskKind::File),
        ("link", DotenvMaskKind::File),
        ("file", DotenvMaskKind::Directory),
        ("file/.env", DotenvMaskKind::File),
        ("link/.env", DotenvMaskKind::File),
    ] {
        assert_eq!(start_with_mask(path, kind).await, temporary, "{path}");
    }
    fs::rename(&skills, sandbox.root.path().join("old")).unwrap();
    let outcome = start_with_mask("file", DotenvMaskKind::File).await;
    assert_eq!(outcome, ExecStartupOutcome::TargetExecSucceeded);
}

#[tokio::test]
async fn root_directory_can_be_listed() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    let lib64 = if Path::new("/lib64").exists() {
        " lib64"
    } else {
        ""
    };
    let expected = format!("bin dev etc lib{lib64} proc skills tmp usr workspace");
    sandbox
        .run_with_every_policy(&format!("test \"$(echo $(ls /))\" = '{expected}'"))
        .await;
}
#[tokio::test]
async fn paths_of_the_operator_can_be_read_and_executed() {
    let Some(mut sandbox) = Sandbox::new() else {
        return;
    };
    let host = tempfile::tempdir().unwrap();
    let tool = host.path().join("toolchain/bin/tool");
    fs::create_dir_all(tool.parent().unwrap()).unwrap();
    sandbox::write_script(&tool, "#!/bin/bash\necho works\n");
    sandbox.readonly_paths = [
        ("toolchain", "/opt/my/toolchain"),
        ("toolchain/bin/tool", "/tool"),
        ("toolchain/bin/tool", "/etc/my/tool.conf"),
    ]
    .map(|(host_path, sandbox)| ReadonlyPath {
        host: host.path().join(host_path),
        sandbox: sandbox.into(),
    })
    .to_vec();
    sandbox
        .run_with_every_policy(
            r#"set -eu
            test "$(/opt/my/toolchain/bin/tool)" = works
            test "$(/tool)" = works
            test "$(ls /opt/my)" = toolchain
            cat /etc/my/tool.conf > /dev/null
            for path in /tool /opt/new /opt/my/toolchain/{new,bin/tool}; do
                if (echo changed >> $path) 2>/dev/null; then exit 9; fi
            done
            "#,
        )
        .await;
}

#[tokio::test]
async fn only_harmless_parts_of_etc_are_visible() {
    let Some(sandbox) = Sandbox::new() else {
        return;
    };
    let user = std::process::Command::new("id")
        .arg("-un")
        .output()
        .unwrap();
    let user = String::from_utf8(user.stdout).unwrap();
    let time = std::process::Command::new("date")
        .arg("+%Z")
        .output()
        .unwrap();
    let time = String::from_utf8(time.stdout).unwrap();
    let certificates = "/etc/ssl/certs/ca-certificates.crt";
    let certificate = if Path::new(certificates).exists() {
        format!("grep -q 'BEGIN CERTIFICATE' {certificates}")
    } else {
        String::new()
    };
    sandbox
        .run_with_every_policy(&format!(
            r#"set -eu
            test "$(id -un)" = "{}"
            test "$(date +%Z)" = "{}"
            bash -lc true
            getent hosts localhost
            {certificate}
            for path in /etc/{{shadow,gshadow,sudoers,machine-id,ssh,ssl/private}}; do
                if [ -e $path ]; then exit 9; fi
            done
            if (echo new > /etc/new) 2>/dev/null; then exit 9; fi
            "#,
            user.trim(),
            time.trim(),
        ))
        .await;
}

#[tokio::test(start_paused = true)]
async fn hanging_probe_is_killed_with_its_children() {
    let root = tempfile::tempdir().unwrap();
    let helper = root.path().join("helper");
    sandbox::write_script(&helper, "#!/bin/sh\nsleep 1000 &\nwait\n");

    let probe = probe_sandbox(root.path(), &helper).await;

    let error = probe.probe_error.unwrap();
    assert!(error.contains("no result within"), "{error}");
}
