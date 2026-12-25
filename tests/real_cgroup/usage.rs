//! What a command has used, in the answers and in the trace.
use super::{
    CgroupConfig, CommandLimits, CommandSupervisor, Duration, cgroup_root, post, runtime_state,
    supervisor,
};
use agent_runtime::trace::JsonlTraceSink;
use serde_json::{Value, json};

const MIB: u64 = 1024 * 1024;
/// Needs 64 MiB at the same time, and then half a second of CPU time in another process.
const BUSY: &str = "head -c 64M /dev/zero | tail -c 64M | wc -c; \
    timeout 0.5 sh -c 'while :; do :; done'";

fn usage(answer: &Value) -> (u64, u64) {
    let number = |name: &str| answer[name].as_u64().unwrap_or_else(|| panic!("{answer}"));
    (number("cpu_ms"), number("memory_peak_bytes"))
}

#[tokio::test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
async fn answers_and_trace_tell_what_a_command_has_used() {
    let workspace = tempfile::tempdir().unwrap();
    let logs = tempfile::tempdir().unwrap();
    let trace = logs.path().join("trace.jsonl");
    let supervisor = supervisor(
        &cgroup_root(),
        env!("CARGO_BIN_EXE_agent-runtime-exec").into(),
    );
    let mut state = runtime_state(workspace.path(), supervisor).await;
    state.trace_sink = JsonlTraceSink::new(trace.clone(), MIB, 1);
    let app = agent_runtime::app(state);

    let exited = post(&app, "/v1/bash", json!({ "command": BUSY })).await;
    assert_eq!(exited["termination"], "exited", "{exited}");
    let (cpu_ms, memory) = usage(&exited);
    assert!((250..5000).contains(&cpu_ms), "{exited}");
    assert!((64 * MIB..256 * MIB).contains(&memory), "{exited}");

    let command = json!({"command": "while :; do :; done", "timeout_ms": 1000});
    let timed_out = post(&app, "/v1/bash", command).await;
    assert_eq!(timed_out["termination"], "timeout", "{timed_out}");
    let (cpu_ms, memory) = usage(&timed_out);
    assert!((250..2000).contains(&cpu_ms), "{timed_out}");
    assert!((1..64 * MIB).contains(&memory), "{timed_out}");

    let command = format!("_=$({BUSY}); echo ready; sleep 1000");
    let exec = post(&app, "/v1/exec", json!({ "command": command })).await;
    let id = &exec["exec_id"];
    let read = json!({"exec_id": id, "wait_ms": 10_000});
    let running = post(&app, "/v1/exec/output", read).await;
    assert_eq!(running["chunks"][0]["data"], "ready\n", "{running}");
    assert!(running.get("cpu_ms").is_none(), "{running}");
    assert!(running.get("memory_peak_bytes").is_none(), "{running}");
    let stopped = post(&app, "/v1/exec/stop", json!({ "exec_id": id })).await;
    assert_eq!(stopped["termination"], "stopped", "{stopped}");
    let (cpu_ms, memory) = usage(&stopped);
    assert!((250..5000).contains(&cpu_ms), "{stopped}");
    assert!((64 * MIB..256 * MIB).contains(&memory), "{stopped}");

    let trace = std::fs::read_to_string(trace).unwrap();
    let records = trace
        .lines()
        .map(|line| serde_json::from_str(line).unwrap());
    let ends = records.filter(|record: &Value| record["op"] != "exec");
    assert_eq!(
        ends.map(|record| usage(&record)).collect::<Vec<_>>(),
        [&exited, &timed_out, &stopped].map(usage)
    );
}

/// A long build in the background is no mistake.
#[tokio::test]
#[ignore = "requires an empty delegated cgroup v2 subtree owned by the test UID"]
async fn background_commands_have_no_cpu_budget() {
    let workspace = tempfile::tempdir().unwrap();
    let mut limits = CommandLimits::approved_defaults();
    limits.cpu_budget = Duration::from_millis(100);
    let root = cgroup_root();
    let helper = env!("CARGO_BIN_EXE_agent-runtime-exec").into();
    let supervisor = CommandSupervisor::production(CgroupConfig { root, limits }, helper).unwrap();
    let state = runtime_state(workspace.path(), supervisor).await;
    let execs = state.execs.clone();
    let app = agent_runtime::app(state);

    let command = json!({ "command": BUSY });
    let answer = post(&app, "/v1/bash", command.clone()).await;
    assert_eq!(answer["termination"], "cpu_budget", "{answer}");
    let exec = post(&app, "/v1/exec", command).await;
    execs.wait_until_ended().await;
    let read = json!({"exec_id": exec["exec_id"]});
    let ended = post(&app, "/v1/exec/output", read).await;
    assert_eq!(ended["termination"], "exited", "{ended}");
}
