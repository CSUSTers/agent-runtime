//! Commands of /v1/exec.
use super::*;
use crate::background::ExecLimits;

const LIMIT: Duration = Duration::from_secs(10);

pub(super) struct Client {
    state: AppState,
    app: Router,
    namespace: &'static str,
}

impl Client {
    fn new(limits: ExecLimits) -> Self {
        let mut state = test_state();
        state.execs = BackgroundExecs::new(limits);
        Self::with_state(state)
    }

    pub(super) fn with_state(state: AppState) -> Self {
        Self {
            app: app(state.clone()),
            state,
            namespace: "ns",
        }
    }

    fn of_namespace(&self, namespace: &'static str) -> Self {
        Self {
            namespace,
            ..Self::with_state(self.state.clone())
        }
    }

    async fn call(&self, path: &str, mut body: serde_json::Value) -> (u16, serde_json::Value) {
        body["namespace"] = json!(self.namespace);
        let answer = timeout(LIMIT, call(&self.app, path, body)).await;
        let (status, body) = answer.expect(path);
        (status.as_u16(), body)
    }

    pub(super) async fn ok(&self, path: &str, body: serde_json::Value) -> serde_json::Value {
        let (status, body) = self.call(path, body).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    pub(super) async fn create(&self, body: serde_json::Value) -> String {
        let status = self.ok("/v1/exec", body).await;
        status["exec_id"].as_str().unwrap().to_string()
    }

    async fn start(&self, command: &str) -> String {
        self.create(json!({ "command": command })).await
    }

    pub(super) async fn output(&self, id: &str, cursor: &str) -> serde_json::Value {
        let body = json!({"exec_id": id, "cursor": cursor, "wait_ms": 10_000});
        self.ok("/v1/exec/output", body).await
    }

    /// Reads until the end. Returns the text of both streams and the last answer.
    pub(super) async fn finish(&self, id: &str) -> (String, serde_json::Value) {
        let mut text = String::new();
        let mut cursor = "0".to_string();
        loop {
            let output = self.output(id, &cursor).await;
            text.push_str(&texts(&output));
            cursor = output["next_cursor"].as_str().unwrap().to_string();
            if output["state"] == "exited" {
                return (text, output);
            }
        }
    }

    async fn ids(&self) -> Vec<String> {
        let list = self.ok("/v1/exec/list", json!({})).await;
        let execs = list["execs"].as_array().unwrap().iter();
        execs
            .map(|exec| exec["exec_id"].as_str().unwrap().to_string())
            .collect()
    }

    pub(super) fn workspace(&self) -> PathBuf {
        test_workspace(&self.state, self.namespace)
    }

    fn trace(&self) -> Vec<serde_json::Value> {
        let trace = std::fs::read_to_string(self.state.trace_sink.path()).unwrap();
        let lines = trace.lines();
        lines
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

pub(super) fn texts(output: &serde_json::Value) -> String {
    let chunks = output["chunks"].as_array().unwrap().iter();
    chunks
        .map(|chunk| chunk["data"].as_str().unwrap())
        .collect()
}

fn assert_error(answer: &(u16, serde_json::Value), status: u16, code: &str) {
    assert_eq!(
        (answer.0, answer.1["code"].as_str()),
        (status, Some(code)),
        "{answer:?}"
    );
}

#[tokio::test]
async fn output_is_read_while_the_command_runs() {
    let client = Client::new(ExecLimits::default());
    let status = client
        .ok(
            "/v1/exec",
            json!({
                "command": "echo one; until test -e go; do sleep 0.01; done; echo two >&2; exit 3",
                "timeout": "1m",
            }),
        )
        .await;
    assert_eq!(status["state"], "running");
    assert_eq!(status["timeout_ms"], 60_000);
    assert!(status.get("termination").is_none());
    let id = status["exec_id"].as_str().unwrap();

    let first = client.output(id, "0").await;
    assert_eq!(first["state"], "running");
    assert_eq!(
        first["chunks"],
        json!([{"stream": "stdout", "data": "one\n"}])
    );
    let cursor = first["next_cursor"].as_str().unwrap();
    // Nothing new, and no waiting.
    let empty = client
        .ok("/v1/exec/output", json!({"exec_id": id, "cursor": cursor}))
        .await;
    assert_eq!(empty["chunks"], json!([]));
    assert_eq!(empty["next_cursor"], cursor);

    std::fs::write(client.workspace().join("go"), "").unwrap();
    let second = client.output(id, cursor).await;
    assert_eq!(
        second["chunks"],
        json!([{"stream": "stderr", "data": "two\n"}])
    );
    let end = client
        .output(id, second["next_cursor"].as_str().unwrap())
        .await;
    assert_eq!(end["state"], "exited");
    assert_eq!(end["termination"], "exited");
    assert_eq!(end["exit_code"], 3);
    assert_eq!(end["dropped_bytes"], 0);
    // It can be read again after the end.
    assert_eq!(client.finish(id).await.0, "one\ntwo\n");
}

#[tokio::test]
async fn unread_output_does_not_stop_the_command() {
    let client = Client::new(ExecLimits {
        output_bytes: 10_000,
        ..Default::default()
    });
    let id = client.start("seq 200000; echo end").await;
    client.state.execs.wait_until_ended().await;

    let (text, output) = client.finish(&id).await;

    let all = (1..=200_000).map(|number| format!("{number}\n"));
    let all = all.collect::<String>() + "end\n";
    assert_eq!(output["exit_code"], 0);
    assert!(all.ends_with(&text));
    assert!((9900..=10_000).contains(&text.len()), "{}", text.len());
    let dropped = client.output(&id, "0").await["dropped_bytes"].as_u64();
    assert_eq!(dropped.unwrap() as usize + text.len(), all.len());
}

#[tokio::test]
async fn binary_output_can_be_encoded() {
    let client = Client::new(ExecLimits::default());
    let id = client.start(r"printf '\xff\x00\xe6'").await;
    client.state.execs.wait_until_ended().await;
    let output = client
        .ok(
            "/v1/exec/output",
            json!({"exec_id": id, "encoding": "base64"}),
        )
        .await;
    assert_eq!(output["chunks"][0]["data"], "/wDm");
    assert_eq!(texts(&client.output(&id, "0").await), "\u{fffd}\0\u{fffd}");
}

#[tokio::test]
async fn stop_kills_all_processes_and_can_be_repeated() {
    let client = Client::new(ExecLimits::default());
    let id = client
        .start("sleep 1000 & echo $! > pid; touch ready; wait")
        .await;
    let ready = client.workspace().join("ready");
    wait_until("the command starts", || ready.exists()).await;
    // A reader that waits learns about the end at once.
    let waiting = client.output(&id, "0");
    let stop = client.ok("/v1/exec/stop", json!({"exec_id": id}));
    let (output, status) = tokio::join!(waiting, stop);

    assert_eq!(output["state"], "exited");
    assert_eq!(status["termination"], "stopped");
    assert_eq!(status["exit_code"], -1);
    #[cfg(target_os = "linux")]
    assert_background_process_exits(&client.workspace().join("pid")).await;
    let again = client.ok("/v1/exec/stop", json!({"exec_id": id})).await;
    assert_eq!(again, status);
}

#[tokio::test]
async fn timeout_ends_the_exec() {
    let client = Client::new(ExecLimits {
        timeout: Duration::from_millis(500),
        ..Default::default()
    });
    for (timeout, timeout_ms) in [("", 500), ("10s", 500), ("50ms", 50)] {
        let body = json!({"command": "echo progress; sleep 1000", "timeout": timeout});
        let id = client.create(body).await;
        let (text, output) = client.finish(&id).await;
        assert_eq!(output["termination"], "timeout");
        assert_eq!(output["timeout_ms"], timeout_ms);
        assert!(text == "progress\n" || timeout_ms == 50, "{text}");
    }
}

#[tokio::test]
async fn unused_exec_is_stopped() {
    let client = Client::new(ExecLimits {
        idle_timeout: Some(Duration::from_millis(300)),
        ..Default::default()
    });
    let used = client.start("sleep 1000").await;
    let unused = client.start("sleep 1000").await;
    // Waiting for output is use. Listing is not.
    let wait = json!({"exec_id": used, "wait_ms": 1000});
    let waiting = client.ok("/v1/exec/output", wait);
    let ends = async {
        let mut ends = Vec::new();
        while ends.len() < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let list = client.ok("/v1/exec/list", json!({})).await;
            for exec in list["execs"].as_array().unwrap() {
                if exec["state"] == "exited" && !ends.contains(exec) {
                    ends.push(exec.clone());
                }
            }
        }
        ends
    };
    let (output, ends) = tokio::join!(waiting, timeout(LIMIT, ends));

    assert_eq!(output["state"], "running");
    let ends = ends.unwrap();
    assert_eq!(ends[0]["exec_id"], unused);
    assert_eq!(ends[1]["exec_id"], used);
    for end in ends {
        assert_eq!(end["termination"], "idle_timeout");
    }
}

#[tokio::test]
async fn idle_time_begins_when_the_command_runs() {
    let idle_timeout = Duration::from_millis(300);
    let mut state = test_state();
    let supervisor = CommandSupervisor::test_direct().with_max_concurrent(1, LIMIT);
    let slot = supervisor.command_slot("other", false).await.unwrap();
    state.bash_health = supervisor.health();
    state.command_supervisor = Some(supervisor);
    state.execs = BackgroundExecs::new(ExecLimits {
        idle_timeout: Some(idle_timeout),
        ..Default::default()
    });
    let client = Client::with_state(state);
    let queue = async {
        tokio::time::sleep(idle_timeout).await;
        drop(slot);
    };
    let (id, ()) = tokio::join!(client.start("sleep 1000"), queue);
    client.state.execs.wait_until_ended().await;

    let end = client.output(&id, "0").await;
    assert_eq!(end["termination"], "idle_timeout");
    assert!(end["duration_ms"].as_u64().unwrap() >= 300, "{end}");
}

#[tokio::test]
async fn number_of_running_execs_is_limited() {
    let mut state = test_state();
    let supervisor =
        CommandSupervisor::test_direct().with_max_concurrent(3, Duration::from_millis(20));
    state.bash_health = supervisor.health();
    state.command_supervisor = Some(supervisor);
    let client = Client::with_state(state);
    let first = client.start("sleep 1000").await;
    client.start("sleep 1000").await;

    let third = client.call("/v1/exec", json!({"command": "true"})).await;
    assert_error(&third, 429, "too_many_execs");
    let other = client.of_namespace("other");
    // The last of the three slots is only for /v1/bash.
    let fourth = other.call("/v1/exec", json!({"command": "true"})).await;
    assert_error(&fourth, 429, "too_many_commands");
    let bash = json!({"command": "echo short"});
    assert_eq!(other.ok("/v1/bash", bash).await["stdout"], "short\n");

    client.ok("/v1/exec/stop", json!({"exec_id": first})).await;
    let replacement = client.start("echo works").await;
    assert_eq!(client.finish(&replacement).await.0, "works\n");
    // An exec that could not start does not count and is not listed.
    assert!(other.ids().await.is_empty());
    assert_eq!(client.ids().await.len(), 3);
}

#[tokio::test]
async fn commands_of_one_namespace_are_limited_together() {
    let mut state = test_state();
    let supervisor = CommandSupervisor::test_direct()
        .with_max_concurrent(4, Duration::from_millis(20))
        .with_max_per_namespace(1);
    state.bash_health = supervisor.health();
    state.command_supervisor = Some(supervisor);
    let client = Client::with_state(state);
    let other = client.of_namespace("other");
    let first = client.start("sleep 1000").await;

    for path in ["/v1/bash", "/v1/exec"] {
        let second = client.call(path, json!({"command": "true"})).await;
        assert_error(&second, 429, "too_many_commands");
        let error = second.1["error"].as_str().unwrap();
        assert!(error.contains("this namespace"), "{error}");
        other.ok(path, json!({"command": "true"})).await;
    }
    client.ok("/v1/exec/stop", json!({"exec_id": first})).await;
    client.ok("/v1/bash", json!({"command": "true"})).await;
}

#[tokio::test]
async fn execs_of_other_namespaces_do_not_exist() {
    let client = Client::new(ExecLimits::default());
    let id = client.start("sleep 1000").await;
    let other = client.of_namespace("other");
    for path in ["/v1/exec/output", "/v1/exec/stdin", "/v1/exec/stop"] {
        let foreign = other.call(path, json!({ "exec_id": id })).await;
        assert_error(&foreign, 404, "exec_not_found");
        let missing = other.call(path, json!({"exec_id": "missing"})).await;
        assert_eq!(foreign, missing);
    }
    assert!(other.ids().await.is_empty());
    let list = client.ok("/v1/exec/list", json!({})).await;
    assert_eq!(list["execs"][0]["state"], "running");
    assert_eq!(list["execs"][0]["command"], "sleep 1000");
}

#[tokio::test]
async fn commands_that_cannot_start_are_errors_of_the_request() {
    let client = Client::new(ExecLimits::default());
    for (body, status, code) in [
        (json!({"command": " "}), 400, "invalid_argument"),
        (
            json!({"command": "true", "timeout": "x"}),
            400,
            "invalid_argument",
        ),
        (
            json!({"command": "true", "cwd": "/etc"}),
            403,
            "path_not_allowed",
        ),
        (
            json!({"command": "true", "env": {"A": 1}}),
            400,
            "runtime_env_request",
        ),
        (
            json!({"command": "true", "stdin": "yes"}),
            422,
            "invalid_body",
        ),
    ] {
        let answer = client.call("/v1/exec", body).await;
        assert_error(&answer, status, code);
    }
    assert!(client.ids().await.is_empty());
    client
        .state
        .command_supervisor
        .as_ref()
        .unwrap()
        .shutdown()
        .await;
    let answer = client.call("/v1/exec", json!({"command": "true"})).await;
    assert_error(&answer, 503, "bash_unavailable");
}

#[tokio::test]
async fn standard_input_is_empty_unless_it_is_requested() {
    let client = Client::new(ExecLimits::default());
    let id = client.start("cat; echo end").await;
    let write = json!({"exec_id": id, "data": "text"});
    assert_eq!(client.finish(&id).await.0, "end\n");
    let answer = client.call("/v1/exec/stdin", write).await;
    assert_error(&answer, 409, "exec_exited");

    let id = client.start("sleep 1000").await;
    let write = json!({"exec_id": id, "data": "text"});
    let answer = client.call("/v1/exec/stdin", write).await;
    assert_error(&answer, 409, "stdin_closed");
}

#[tokio::test]
async fn standard_input_can_be_written_and_closed() {
    let client = Client::new(ExecLimits::default());
    let id = client
        .create(json!({"command": "read line; echo \"got $line\"; wc -c", "stdin": true}))
        .await;
    let write = async |body: serde_json::Value| {
        let mut body = body;
        body["exec_id"] = json!(id);
        client.call("/v1/exec/stdin", body).await
    };
    let (_, written) = write(json!({"data": "汉字\n"})).await;
    assert_eq!(written, json!({"bytes_written": 7, "eof": false}));
    assert_eq!(texts(&client.output(&id, "0").await), "got 汉字\n");
    let invalid = write(json!({"data": "%", "encoding": "base64"})).await;
    assert_error(&invalid, 400, "invalid_argument");
    write(json!({"data": "/wDm", "encoding": "base64"})).await;
    let long = "x".repeat(100_000);
    let (_, written) = write(json!({"data": long, "eof": true})).await;
    assert_eq!(written, json!({"bytes_written": 100_000, "eof": true}));
    assert_eq!(client.finish(&id).await.0, "got 汉字\n100003\n");
}

#[tokio::test]
async fn full_pipe_is_reported_with_the_written_bytes() {
    let client = Client::new(ExecLimits::default());
    let id = client
        .create(json!({
            "command": "until test -e go; do sleep 0.01; done; cat | tr -d x | wc -c",
            "stdin": true,
        }))
        .await;
    let text = "x汉".repeat(30_000);
    let write = |rest: &str, wait_ms: u64| json!({"exec_id": id, "data": rest, "eof": true, "wait_ms": wait_ms});
    let first = client.ok("/v1/exec/stdin", write(&text, 50)).await;
    assert_eq!(first["eof"], false);
    let written = first["bytes_written"].as_u64().unwrap() as usize;
    assert!(written > 0 && written < text.len(), "{written}");
    let full = client
        .ok("/v1/exec/stdin", write(&text[written..], 0))
        .await;
    assert_eq!(full, json!({"bytes_written": 0, "eof": false}));

    std::fs::write(client.workspace().join("go"), "").unwrap();
    // The slice panics if the pipe took half a character.
    let second = client
        .ok("/v1/exec/stdin", write(&text[written..], 10_000))
        .await;
    assert_eq!(second["eof"], true);
    assert_eq!(client.finish(&id).await.0, "90000\n");
}

#[tokio::test]
async fn shell_with_standard_input_is_a_session() {
    let client = Client::new(ExecLimits::default());
    let id = client
        .create(json!({"command": "bash", "stdin": true}))
        .await;
    for line in ["mkdir sub; cd sub; X=1\n", "echo \"$X $(basename $PWD)\"\n"] {
        let body = json!({"exec_id": id, "data": line});
        client.ok("/v1/exec/stdin", body).await;
    }
    assert_eq!(texts(&client.output(&id, "0").await), "1 sub\n");
    client.ok("/v1/exec/stop", json!({"exec_id": id})).await;
}

#[tokio::test]
async fn ended_execs_are_forgotten_after_a_time_and_when_there_are_too_many() {
    let client = Client::new(ExecLimits {
        max_ended: 2,
        ..Default::default()
    });
    let long = client.start("sleep 1000").await;
    let mut ended = Vec::new();
    for _ in 0..4 {
        let id = client.start("true").await;
        client.finish(&id).await;
        ended.push(id);
    }
    // The owner of the last one removes the oldest one right after the end is visible.
    let expected = [&long, &ended[2], &ended[3]];
    timeout(LIMIT, async {
        while client.ids().await.iter().collect::<Vec<_>>() != expected {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    let client = Client::new(ExecLimits {
        retention: Duration::from_millis(200),
        ..Default::default()
    });
    let id = client.start("echo kept").await;
    assert_eq!(client.finish(&id).await.0, "kept\n");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let answer = client.call("/v1/exec/output", json!({"exec_id": id})).await;
    assert_error(&answer, 404, "exec_not_found");
}

#[tokio::test]
async fn forgotten_exec_needs_no_memory() {
    let client = Client::new(ExecLimits {
        max_ended: 1,
        ..Default::default()
    });
    let id = client.start("echo kept").await;
    client.finish(&id).await;
    let key = crate::identity::namespace_storage_key("ns");
    let first = Arc::downgrade(&client.state.execs.get(&id, &key).unwrap());
    let next = client.start("true").await;
    client.finish(&next).await;

    wait_until("nobody has the output", || first.strong_count() == 0).await;
}

#[tokio::test]
async fn trace_has_a_record_for_the_start_and_one_for_the_end() {
    let client = Client::new(ExecLimits::default());
    let id = client.start("exit 7").await;
    client.finish(&id).await;
    client.call("/v1/exec", json!({"command": ""})).await;
    let mut trace = client.trace();
    trace.sort_by_key(|record| record["op"] != "exec");
    let [start, failed, end] = trace.as_slice() else {
        panic!("{trace:?}")
    };
    assert_eq!(start["ok"], true);
    assert_eq!(failed["code"], "invalid_argument");
    assert_eq!(end["op"], "exec_end");
    assert_eq!(end["termination"], "exited");
    assert_eq!(end["exit_code"], 7);
    // Only a cgroup counts these.
    assert!(end.get("cpu_ms").is_none() && end.get("memory_peak_bytes").is_none());
    assert_eq!(start["command_id_hash"], crate::hash(&id));
    assert_eq!(end["command_id_hash"], start["command_id_hash"]);
    assert_eq!(end["run_id_hash"], crate::hash("run"));
}

#[tokio::test]
async fn caller_that_leaves_during_the_start_cancels_it() {
    let mut state = test_state();
    let supervisor = CommandSupervisor::test_direct().with_max_concurrent(1, LIMIT);
    state.bash_health = supervisor.health();
    state.command_supervisor = Some(supervisor);
    let client = Client::with_state(state);
    let first = client.start("sleep 1000").await;
    let waiting = client.call("/v1/exec", json!({"command": "touch executed"}));
    assert!(timeout(Duration::from_millis(50), waiting).await.is_err());

    wait_until("the start is canceled", || {
        client.state.execs.count().0 == 1
    })
    .await;
    client.ok("/v1/exec/stop", json!({"exec_id": first})).await;
    let next = client.start("ls").await;
    assert_eq!(client.finish(&next).await.0, "");
}

#[tokio::test]
async fn shutdown_ends_execs_and_records_it() {
    let client = Client::new(ExecLimits::default());
    let id = client.start("echo started; sleep 1000").await;
    client.output(&id, "0").await;
    let supervisor = client.state.command_supervisor.as_ref().unwrap();
    supervisor.shutdown().await;
    client.state.execs.wait_until_ended().await;

    let end = client.trace().pop().unwrap();
    assert_eq!(end["termination"], "canceled");
    let (text, output) = client.finish(&id).await;
    assert_eq!(text, "started\n");
    assert_eq!(output["termination"], "canceled");
}

#[tokio::test]
async fn metrics_count_execs() {
    let client = Client::new(ExecLimits::default());
    let id = client.start("true").await;
    client.finish(&id).await;
    let id = client.start("sleep 1000").await;
    client.ok("/v1/exec/stop", json!({"exec_id": id})).await;
    client.start("sleep 1000").await;
    let response = client.app.clone().oneshot(get_request("/metrics"));
    let body = to_bytes(response.await.unwrap().into_body(), usize::MAX);
    let text = String::from_utf8(body.await.unwrap().to_vec()).unwrap();
    for sample in [
        "agent_runtime_execs_running 1",
        "agent_runtime_execs_ended 2",
        r#"agent_runtime_commands_total{result="exited"} 1"#,
        r#"agent_runtime_commands_total{result="stopped"} 1"#,
    ] {
        assert!(text.lines().any(|line| line == sample), "{text}");
    }
}
