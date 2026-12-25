//! Tools for models: `/v1/tools` and `/v1/tools/call`.
use super::*;
use crate::background::ExecLimits;
use serde_json::Value;

async fn list_tools(app: &Router, query: &str) -> Vec<Value> {
    let (status, body) = get(app, &format!("/v1/tools{query}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["tools"].as_array().unwrap().clone()
}

fn names(tools: &[Value]) -> Vec<&str> {
    let names = tools.iter().map(|tool| tool["name"].as_str());
    names.map(Option::unwrap).collect()
}

async fn description(state: &AppState, query: &str, name: &str) -> String {
    let tools = list_tools(&app(state.clone()), query).await;
    let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
    tool["description"].as_str().unwrap().to_string()
}

async fn use_tool(app: &Router, name: &str, arguments: &Value) -> Value {
    let body = json!({"name": name, "arguments": arguments});
    let (status, answer) = call(app, "/v1/tools/call", body).await;
    assert_eq!(status, StatusCode::OK, "{name} {arguments}: {answer}");
    answer
}

/// Returns the `result` of a call that is no mistake.
async fn assert_text(app: &Router, name: &str, arguments: Value, text: &str) -> Value {
    let mut answer = use_tool(app, name, &arguments).await;
    let result = answer.as_object_mut().unwrap().remove("result");
    assert_eq!(
        answer,
        json!({"text": text, "is_error": false}),
        "{name} {arguments}"
    );
    result.unwrap()
}

async fn assert_mistake(app: &Router, name: &str, arguments: Value, text: &str) {
    assert_eq!(
        use_tool(app, name, &arguments).await,
        json!({"text": text, "is_error": true, "code": "invalid_argument"}),
        "{name} {arguments}"
    );
}

#[tokio::test]
async fn the_bash_tools_exist_only_with_bash() {
    let mut state = test_state();
    let app_with_bash = app(state.clone());
    let tools = list_tools(&app_with_bash, "").await;
    assert_eq!(
        names(&tools),
        [
            "bash",
            "bash_output",
            "bash_stop",
            "read",
            "write",
            "edit",
            "list",
            "grep"
        ]
    );
    // Models cache their prompt.
    assert_eq!(list_tools(&app_with_bash, "").await, tools);
    let all = "bash, bash_output, bash_stop, read, write, edit, list, grep";
    let text = format!("unknown tool, use one of: {all}");
    assert_mistake(&app_with_bash, "Bash", json!({"command": "ls"}), &text).await;

    state.command_supervisor = None;
    state.bash_health = BashHealth::disabled();
    let app = app(state);
    let without = list_tools(&app, "").await;
    assert_eq!(names(&without), names(&tools[3..]));
    let text = "unknown tool, use one of: read, write, edit, list, grep";
    assert_mistake(&app, "bash", json!({"command": "ls"}), text).await;
}

/// The schemas and the types of the arguments are written separately.
#[tokio::test]
async fn schemas_describe_the_arguments_that_exist() {
    let app = app(test_state());
    for tool in list_tools(&app, "").await {
        let name = tool["name"].as_str().unwrap();
        let schema = &tool["input_schema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let properties = schema["properties"].as_object().unwrap();
        let required = schema["required"].as_array().unwrap().iter();
        let required = required.map(|name| name.as_str().unwrap());
        let required = required.collect::<Vec<_>>();

        let answer = use_tool(&app, name, &json!({"other": 1})).await;
        let text = answer["text"].as_str().unwrap();
        let (_, known) = text.split_once("`other`, expected ").unwrap();
        let mut known = known.split('`').skip(1).step_by(2).collect::<Vec<_>>();
        known.sort();
        assert_eq!(known, properties.keys().collect::<Vec<_>>(), "{name}");

        for (property, schema) in properties {
            let valid = |names: &[&str]| {
                let valid = names.iter().map(|name| (name.to_string(), json!("x")));
                valid.collect::<serde_json::Map<_, _>>()
            };
            let mut arguments = valid(&required);
            arguments.insert(property.clone(), json!([]));
            let expected = match schema["type"].as_str().unwrap() {
                "string" => "a string",
                "boolean" => "a boolean",
                "integer" if property == "start_line" => "i64",
                "integer" if property == "timeout_seconds" => "a nonzero u64",
                "integer" => "u64",
                other => panic!("{other}"),
            };
            let text = format!("{property}: invalid type: sequence, expected {expected}");
            assert_mistake(&app, name, arguments.into(), &text).await;

            let others = required.iter().filter(|name| *name != property).copied();
            let mut arguments = valid(&others.collect::<Vec<_>>());
            if required.contains(&property.as_str()) {
                let text = format!("missing field `{property}`");
                assert_mistake(&app, name, arguments.into(), &text).await;
            } else {
                // Some hosts send null for everything that the model has left out.
                arguments.insert(property.clone(), Value::Null);
                let answer = use_tool(&app, name, &arguments.into()).await;
                assert_ne!(answer["code"], "invalid_argument", "{name}: {answer}");
            }
        }
    }
}

#[tokio::test]
async fn descriptions_depend_on_the_deployment() {
    let mut state = test_state();
    state.execs = BackgroundExecs::new(ExecLimits {
        idle_timeout: None,
        ..Default::default()
    });
    let bash = description(&state, "", "bash").await;
    assert!(bash.contains("\n- It is stopped after 5 seconds. For longer work set `background`"));
    assert!(bash.contains("\n- Output over 128 bytes is cut in the middle."));
    assert!(!bash.contains("Programs"), "{bash}");
    state.programs.set(vec!["git", "python3"]).unwrap();
    let bash = description(&state, "", "bash").await;
    let programs = "\n- Programs besides the usual Unix tools: git, python3. No system packages";
    assert!(bash.contains(programs), "{bash}");

    let same_command = "\n- Commands have separate networks: start a server and its client in";
    assert!(bash.contains(same_command), "{bash}");
    let mut proot = state.clone();
    proot.bash_sandbox.effective = BashSandboxMode::Proot;
    let mut without_loopback = state.clone();
    without_loopback.bash_sandbox.loopback_error = Some("error".into());
    for state in [proot, without_loopback] {
        let bash = description(&state, "", "bash").await;
        let no_servers = "\n- Programs cannot use 127.0.0.1, so servers do not work.";
        assert!(bash.contains(no_servers), "{bash}");
        assert!(!bash.contains(same_command), "{bash}");
    }

    let deleted = " Its output is deleted 300 seconds after its end.";
    let idle = " A background command is stopped when nobody has asked for 600 seconds.";
    let output = description(&state, "", "bash_output").await;
    assert!(output.ends_with(deleted), "{output}");
    assert!(!output.contains("nobody"), "{output}");
    state.execs = Default::default();
    let output = description(&state, "", "bash_output").await;
    assert!(output.ends_with(&(idle.to_string() + deleted)), "{output}");
    let tools = list_tools(&app(state.clone()), "").await;
    let timeout = &tools[0]["input_schema"]["properties"]["timeout_seconds"];
    assert_eq!(timeout["maximum"], 3600);
    assert_eq!(
        timeout["description"],
        "Stop the command after this time. Default and maximum: 5, with `background` 3600"
    );

    let mut other_default = state.clone();
    other_default.fetch_proxy = state.fetch_proxy.clone().with_policy("none");
    let mut without_fetch = state.clone();
    without_fetch.fetch_proxy = RuntimeFetchProxy::disabled(state.workspace_budget.clone());
    for (state, query, has_network) in [
        (&state, "", true),
        (&state, "?fetch_policy=none", false),
        (&state, "?other=1&fetch_policy=code-host", true),
        (&other_default, "", false),
        (&other_default, "?fetch_policy=code-host", true),
        (&without_fetch, "?fetch_policy=code-host", false),
    ] {
        let bash = description(state, query, "bash").await;
        let without = bash.contains("\n- There is no network.");
        let with = bash.contains("\n- Only `fetch` reaches the network");
        assert_eq!((with, without), (has_network, !has_network), "{query}");
    }
    let (status, body) = get(&app(state), "/v1/tools?fetch_policy=a+b").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "invalid_argument");
}

fn add_skills(state: &mut AppState, skills: &[(String, String)]) {
    let root = state.skills_root.clone().unwrap();
    for (name, description) in skills {
        std::fs::create_dir(root.join(name)).unwrap();
        let content = format!("---\ndescription: {description}\n---\n");
        std::fs::write(root.join(name).join("SKILL.md"), content).unwrap();
    }
    state.skill_snapshot = skills::FrozenSkillSnapshot::load(Some(&root)).unwrap();
}

/// Some model APIs refuse a longer description.
const MAX_DESCRIPTION_CHARS: usize = 1024;

#[tokio::test]
async fn read_names_every_skill() {
    let mut state = test_state();
    assert!(!description(&state, "", "read").await.contains("kill"));

    let long = ("long".to_string(), "描述".repeat(500));
    let short = ("short".to_string(), "Makes charts.".to_string());
    add_skills(&mut state, &[long, short]);
    let read = description(&state, "", "read").await;
    let lines = read.lines().collect::<Vec<_>>();
    assert_eq!(
        lines[1],
        "Skills are instructions and scripts for special tasks. If one fits your task, read \
         /skills/NAME/SKILL.md before you start:"
    );
    let [long, short] = lines[2..] else {
        panic!("{read}")
    };
    // Each gets half of the space, and only the first one needs it.
    assert!(long.starts_with("- long: 描述") && long.ends_with("…"));
    assert_eq!(short, "- short: Makes charts.");
    let used = MAX_DESCRIPTION_CHARS - lines[..2].join("\n").chars().count();
    assert_eq!(1 + long.chars().count(), used / 2);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn no_description_is_too_long_for_a_model() {
    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    let mut state = test_state();
    state.max_output_chars = 1024 * 1024;
    state.command_timeout = DAY;
    state.execs = BackgroundExecs::new(ExecLimits {
        timeout: DAY,
        idle_timeout: Some(DAY),
        ..Default::default()
    });
    let programs = crate::self_check::PROGRAMS.to_vec();
    state.programs.set(programs).unwrap();
    let skills = (10..40).map(|number| (format!("skill-{number}"), "word ".repeat(200)));
    let skills = skills.collect::<Vec<_>>();
    add_skills(&mut state, &skills);

    let tools = list_tools(&app(state), "").await;
    for tool in &tools {
        let description = tool["description"].as_str().unwrap();
        let chars = description.chars().count();
        assert!(chars <= MAX_DESCRIPTION_CHARS, "{chars}: {description}");
    }
    let read = tools[3]["description"].as_str().unwrap();
    assert_eq!(read.chars().count(), MAX_DESCRIPTION_CHARS);
    for (name, _) in skills {
        assert!(read.contains(&format!("\n- {name}: word")), "{read}");
    }
}

#[tokio::test]
async fn files_are_written_read_changed_and_found() {
    let app = app(test_state());
    let long_line = format!("{}\nend\n", "x".repeat(200));
    for (tool, arguments, text) in [
        ("list", json!({}), "[empty directory]"),
        (
            "write",
            json!({"path": "src/a.txt", "content": "one\ntwo\ntwo\n"}),
            "Wrote 12 bytes to src/a.txt",
        ),
        (
            "read",
            json!({"path": "/workspace/src/a.txt"}),
            "one\ntwo\ntwo\n",
        ),
        (
            "read",
            json!({"path": "src/a.txt", "max_lines": 1}),
            "one\n[more lines, continue with start_line 2]",
        ),
        (
            "read",
            json!({"path": "src/a.txt", "start_line": -1}),
            "two\n",
        ),
        (
            "read",
            json!({"path": "src/a.txt", "start_line": 5}),
            "[the file has no line 5]",
        ),
        (
            "edit",
            json!({"path": "src/a.txt", "old_string": "one\n", "new_string": ""}),
            "Replaced once in src/a.txt",
        ),
        (
            "edit",
            json!({"path": "src/a.txt", "old_string": "two", "new_string": "2(", "replace_all": true}),
            "Replaced 2 times in src/a.txt",
        ),
        ("read", json!({"path": "src/a.txt"}), "2(\n2(\n"),
        (
            "write",
            json!({"path": "empty", "content": ""}),
            "Wrote 0 bytes to empty",
        ),
        ("read", json!({"path": "empty"}), "[empty file]"),
        (
            "write",
            json!({"path": "long", "content": long_line}),
            "Wrote 205 bytes to long",
        ),
        (
            "read",
            json!({"path": "long"}),
            &format!(
                "{}\n[line 1 is too long, this is only its beginning]\n\
                 [more lines, continue with start_line 2]",
                "x".repeat(128)
            ),
        ),
        (
            "list",
            json!({}),
            "/workspace/empty  0 bytes\n/workspace/long  205 bytes\n/workspace/src/",
        ),
        (
            "list",
            json!({"path": "src", "recursive": true}),
            "/workspace/src/a.txt  6 bytes",
        ),
        (
            "grep",
            json!({"pattern": "^2", "path": "src"}),
            "/workspace/src/a.txt:1:2(\n/workspace/src/a.txt:2:2(\n",
        ),
        // No valid expression, so it is plain text.
        (
            "grep",
            json!({"pattern": "2("}),
            "/workspace/src/a.txt:1:2(\n/workspace/src/a.txt:2:2(\n",
        ),
        ("grep", json!({"pattern": "absent"}), "[no match]"),
    ] {
        let result = assert_text(&app, tool, arguments.clone(), text).await;
        if ["read", "list", "grep"].contains(&tool) {
            let mut arguments = arguments;
            if tool == "read" && arguments.get("start_line").is_none() {
                arguments["start_line"] = json!(1);
            }
            let (_, answer) = call(&app, &format!("/v1/{tool}"), arguments).await;
            assert_eq!(result, answer);
        } else {
            assert_eq!(result["ok"], true, "{result}");
        }
    }
}

#[tokio::test]
async fn a_repository_does_not_hide_the_files_of_the_project() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    std::fs::create_dir_all(workspace.join(".git")).unwrap();
    std::fs::write(workspace.join(".git/config"), "name\n").unwrap();
    std::fs::write(workspace.join("a.txt"), "name\n").unwrap();
    let app = app(state);
    for (tool, arguments, text) in [
        (
            "list",
            json!({"recursive": true}),
            "/workspace/a.txt  5 bytes",
        ),
        (
            "list",
            json!({"path": ".git"}),
            "/workspace/.git/config  5 bytes",
        ),
        (
            "grep",
            json!({"pattern": "name"}),
            "/workspace/a.txt:1:name\n",
        ),
        (
            "grep",
            json!({"pattern": "name", "path": ".git"}),
            "/workspace/.git/config:1:name\n",
        ),
    ] {
        assert_text(&app, tool, arguments, text).await;
    }
}

#[tokio::test]
async fn incomplete_answers_say_so() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("a"), "x".repeat(70_000)).unwrap();
    let app = app(state);
    let text = "[no match]\n[search incomplete: only the first 64 KiB of some lines were searched]\n\
                [truncated]";
    assert_text(&app, "grep", json!({"pattern": "absent"}), text).await;

    // The answer has room for 128 bytes.
    let entry = |number: usize| format!("/workspace/f{number:04}  0 bytes\n");
    let shown = |numbers: std::ops::Range<usize>| numbers.map(entry).collect::<String>();
    std::fs::remove_file(workspace.join("a")).unwrap();
    for (count, last_line) in [
        (5, "[1 more entries, list a subdirectory]"),
        (1001, "[more entries, list a subdirectory]"),
    ] {
        for number in 0..count {
            std::fs::write(workspace.join(format!("f{number:04}")), "").unwrap();
        }
        let text = shown(0..4) + last_line;
        assert_text(&app, "list", json!({}), &text).await;
    }
}

#[tokio::test]
async fn mistakes_of_the_model_have_the_error_of_the_endpoint() {
    let state = test_state();
    let app = app(state);
    let write = json!({"path": "a.txt", "content": "text text"});
    call(&app, "/v1/write", write).await;
    for (tool, arguments) in [
        ("read", json!({"path": "missing"})),
        ("read", json!({"path": "/etc/passwd"})),
        ("read", json!({"path": "a.txt", "start_line": 0})),
        ("write", json!({"path": "/skills/a", "content": ""})),
        (
            "edit",
            json!({"path": "a.txt", "old_string": "other", "new_string": ""}),
        ),
        (
            "edit",
            json!({"path": "a.txt", "old_string": "text", "new_string": ""}),
        ),
        ("list", json!({"path": "a.txt"})),
        ("grep", json!({"pattern": "\\w{5000}"})),
        ("bash", json!({"command": " "})),
        ("bash", json!({"command": "exit 0", "cwd": "../x"})),
    ] {
        let endpoint = format!("/v1/{tool}");
        let (status, error) = call(&app, &endpoint, arguments.clone()).await;
        assert!(status.is_client_error(), "{tool} {arguments}: {error}");
        let answer = use_tool(&app, tool, &arguments).await;
        let expected = json!({"text": error["error"], "is_error": true, "code": error["code"]});
        assert_eq!(answer, expected, "{tool} {arguments}");
    }
    for tool in ["bash_output", "bash_stop"] {
        let answer = use_tool(&app, tool, &json!({"exec_id": "unknown"})).await;
        assert_eq!(answer["code"], "exec_not_found", "{answer}");
    }

    let metrics = app.oneshot(get_request("/metrics")).await.unwrap();
    let metrics = to_bytes(metrics.into_body(), usize::MAX).await.unwrap();
    let sample = r#"agent_runtime_requests_total{op="tools/call",code="exec_not_found"} 2"#;
    assert!(String::from_utf8_lossy(&metrics).contains(sample));
}

#[tokio::test]
async fn arguments_are_an_object_or_a_string_that_contains_one() {
    let state = test_state();
    let trace = state.trace_sink.path().to_path_buf();
    let app = app(state);
    let write = json!({"path": "a/b.txt", "content": ""});
    call(&app, "/v1/write", write).await;
    let default = "/workspace/a/";
    for (arguments, text) in [
        (json!({"path": "a"}), "/workspace/a/b.txt  0 bytes"),
        (json!("{\"path\": \"a\"}"), "/workspace/a/b.txt  0 bytes"),
        (json!({}), default),
        (json!(""), default),
        (json!(null), default),
    ] {
        assert_text(&app, "list", arguments, text).await;
    }
    let (_, answer) = call(&app, "/v1/tools/call", json!({"name": "list"})).await;
    assert_eq!(answer["text"], default);

    let before = std::fs::read(&trace).unwrap();
    for (arguments, text) in [
        (
            json!("{\"path\": "),
            "the arguments are not a JSON object: EOF while parsing a value at line 1 column 9",
        ),
        (
            json!("[\"my-secret\"]"),
            "the arguments are not a JSON object: invalid type: sequence, expected a map at line 1 \
             column 0",
        ),
        (
            json!({"path": "a", "my-secret": 5}),
            "my-secret: unknown field `my-secret`, expected `path` or `recursive`",
        ),
        (
            json!("{\"recursive\": \"my-secret\"}"),
            "recursive: invalid type: string \"my-secret\", expected a boolean",
        ),
    ] {
        assert_mistake(&app, "list", arguments, text).await;
    }
    let many = json!({"path": vec![0; 10_000]}).to_string();
    let answer = use_tool(&app, "list", &json!(many)).await;
    assert_eq!(answer["text"], "more than 10000 values in one request");
    // The errors repeat what the model has written, and only the model may see that.
    assert_eq!(std::fs::read(&trace).unwrap(), before);

    for arguments in [json!(5), json!(true), json!([])] {
        let body = json!({"name": "list", "arguments": arguments});
        let (status, error) = call(&app, "/v1/tools/call", body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error["code"], "invalid_body");
        assert_eq!(
            error["error"],
            "field `arguments` is invalid: expected an object or a string"
        );
    }
}

#[tokio::test]
async fn mistakes_of_the_host_program_are_http_errors() {
    let app = app(test_state());
    let global = json!({"source": "runtime-global", "name": "none", "skill_sha256": "0"});
    for (field, value, code, only_bash) in [
        ("other", json!(1), "invalid_body", false),
        ("namespace", json!(null), "invalid_body", false),
        ("namespace", json!(" "), "invalid_argument", false),
        ("run_id", json!(""), "invalid_argument", false),
        ("cwd", json!("/etc"), "path_not_allowed", false),
        ("cwd", json!("a/../b"), "path_not_allowed", false),
        ("cwd", json!("a "), "invalid_argument", false),
        ("env", json!({"PATH": "x"}), "runtime_env_reserved", true),
        ("skill_env", json!([global]), "runtime_env_skill", true),
        ("fetch_policy", json!("a b"), "invalid_argument", true),
        (
            "fetch_credentials",
            json!({"a b": "x"}),
            "invalid_argument",
            true,
        ),
    ] {
        // Found before the mistake of the model. Files need no environment and no network.
        for tool in ["bash", "read"] {
            let body = json!({"name": tool, "arguments": {"wrong": 1}, field: value});
            let (status, answer) = call(&app, "/v1/tools/call", body).await;
            if only_bash && tool == "read" {
                assert_eq!(answer["is_error"], true, "{field}: {answer}");
                continue;
            }
            assert!(status.is_client_error(), "{tool} {field}: {answer}");
            assert_eq!(answer["code"], code, "{tool} {field}: {answer}");
        }
    }
}

#[tokio::test]
async fn errors_that_the_model_cannot_solve_are_http_errors() {
    let mut state = test_state();
    state.workspace_budget = WorkspaceBudget::with_capacity_probe(
        &state.workspace_root,
        1024,
        std::sync::Arc::new(|_: &Path| Ok(3)),
    )
    .unwrap();
    state.bash_health.latch_enforcement_failure("test");
    let app = app(state);
    let (upload, finish) = stalled_upload(&app, "ns", "busy", 1).await;
    for (tool, arguments, code, retryable) in [
        (
            "write",
            json!({"path": "busy", "content": ""}),
            "destination_busy",
            true,
        ),
        (
            "write",
            json!({"path": "new", "content": "text"}),
            "disk_full",
            false,
        ),
        (
            "bash",
            json!({"command": "exit 0"}),
            "bash_unavailable",
            true,
        ),
    ] {
        let body = json!({"name": tool, "arguments": arguments});
        let (status, error) = call(&app, "/v1/tools/call", body).await;
        assert!(!status.is_success(), "{tool}");
        assert_eq!(error["code"], code, "{tool}");
        assert_eq!(error["retryable"], retryable, "{tool}");
    }
    drop(finish);
    assert_eq!(upload.await.unwrap(), StatusCode::OK);
}

#[cfg(unix)]
mod commands {
    use super::*;

    #[tokio::test]
    async fn the_text_shows_the_output_and_how_the_command_ended() {
        let app = app(test_state());
        for (command, text) in [
            ("echo out", "out\n"),
            (
                "printf out; echo err >&2; exit 2",
                "out\n[stderr]\nerr\n[exit code 2]",
            ),
            ("printf err >&2", "[stderr]\nerr"),
            ("true", "[no output]"),
            ("false", "[exit code 1]"),
            ("printf out; kill -KILL $$", "out\n[killed by signal 9]"),
        ] {
            let result = assert_text(&app, "bash", json!({"command": command}), text).await;
            assert!(result["exit_code"].is_i64(), "{result}");
        }
        let short = json!({"command": "echo out; sleep 10", "timeout_seconds": 1});
        assert_text(&app, "bash", short, "out\n[stopped after 1 seconds]").await;
        // The maximum counts.
        let long = json!({"command": "true", "timeout_seconds": u64::MAX});
        let result = assert_text(&app, "bash", long, "[no output]").await;
        assert_eq!(result["timeout_ms"], 5000);
    }

    #[tokio::test]
    async fn the_host_program_sets_the_directory_and_the_environment() {
        let state = test_state();
        let workspace = test_workspace(&state, "ns");
        let execs = state.execs.clone();
        let app = app(state);
        for (arguments, file) in [
            (json!({}), "project/file"),
            (json!({"cwd": "sub"}), "project/sub/file"),
            (json!({"cwd": " /workspace"}), "file"),
        ] {
            let mut arguments = arguments;
            arguments["command"] = json!("printf \"$NAME\" > file");
            let body = json!({
                "name": "bash",
                "arguments": arguments,
                "cwd": "project",
                "env": {"NAME": "value"},
            });
            let (_, answer) = call(&app, "/v1/tools/call", body).await;
            assert_eq!(answer["text"], "[no output]", "{answer}");
            let content = std::fs::read_to_string(workspace.join(file)).unwrap();
            assert_eq!(content, "value", "{file}");
            std::fs::remove_file(workspace.join(file)).unwrap();
        }

        let body = json!({
            "name": "bash",
            "arguments": {
                // `cat` ends at once, because the input is empty.
                "command": "cat; printf \"$NAME\" > file",
                "background": true,
                "cwd": "sub",
                "timeout_seconds": 20,
            },
            "cwd": "project",
            "env": {"NAME": "value"},
        });
        let (_, answer) = call(&app, "/v1/tools/call", body).await;
        assert_eq!(answer["result"]["timeout_ms"], 20_000, "{answer}");
        execs.wait_until_ended().await;
        for (tool, arguments, text) in [
            ("read", json!({"path": "sub/file"}), "value"),
            (
                "edit",
                json!({"path": "sub/file", "old_string": "value", "new_string": "new"}),
                "Replaced once in sub/file",
            ),
            (
                "grep",
                json!({"pattern": "new", "path": "sub"}),
                "/workspace/project/sub/file:1:new\n",
            ),
            (
                "write",
                json!({"path": "sub/file", "content": ""}),
                "Wrote 0 bytes to sub/file",
            ),
            (
                "list",
                json!({"path": "sub"}),
                "/workspace/project/sub/file  0 bytes",
            ),
        ] {
            let body = json!({"name": tool, "arguments": arguments, "cwd": "project"});
            let (_, answer) = call(&app, "/v1/tools/call", body).await;
            assert_eq!(answer["text"], text, "{tool}");
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn closing_the_connection_ends_the_command() {
        let state = test_state();
        let pid_file = test_workspace(&state, "ns").join("pid");
        let command = "echo $$ > pid.tmp; mv pid.tmp pid; exec sleep 30";
        let body = json!({"name": "bash", "arguments": {"command": command}});
        let request = app(state).oneshot(request_in_ns("/v1/tools/call", body));
        let request = tokio::spawn(request);
        wait_until("the command starts", || pid_file.exists()).await;
        request.abort();
        assert_background_process_exits(&pid_file).await;
    }

    async fn start(app: &Router, command: &str) -> Value {
        let arguments = json!({"command": command, "background": true});
        let answer = use_tool(app, "bash", &arguments).await;
        let id = &answer["result"]["exec_id"];
        let text = format!(
            "Started. Use `bash_output` with this exec_id: {}",
            id.as_str().unwrap()
        );
        assert_eq!(answer["text"], text);
        json!({ "exec_id": id })
    }

    #[tokio::test]
    async fn output_in_the_background_is_returned_once() {
        let state = test_state();
        let workspace = test_workspace(&state, "ns");
        let execs = state.execs.clone();
        let app = app(state);
        let command = "echo one; until test -e go; do sleep 0.01; done; echo two >&2; printf 3; \
                       until test -e end; do sleep 0.01; done; exit 4";
        let id = start(&app, command).await;
        assert_text(&app, "bash_output", id.clone(), "one\n[still running]").await;
        let mut at_once = id.clone();
        at_once["wait_seconds"] = json!(0);
        assert_text(&app, "bash_output", at_once, "[still running]").await;

        // Of two calls at once, only one returns it.
        let mut briefly = id.clone();
        briefly["wait_seconds"] = json!(1);
        let go = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            std::fs::write(workspace.join("go"), "").unwrap();
        };
        let (first, second, ()) = tokio::join!(
            use_tool(&app, "bash_output", &briefly),
            use_tool(&app, "bash_output", &briefly),
            go,
        );
        let rest = use_tool(&app, "bash_output", &briefly).await;
        let texts = [first, second, rest].map(|answer| {
            let text = answer["text"].as_str().unwrap();
            let text = text.strip_suffix("[still running]").expect(text);
            text.strip_suffix("\n").unwrap_or(text).to_string()
        });
        assert_eq!(texts.concat().replace('\n', ""), "two3", "{texts:?}");

        // Another reader does not change what is new.
        let read = async || {
            let (_, output) = call(&app, "/v1/exec/output", id.clone()).await;
            background_exec::texts(&output)
        };
        assert_eq!(read().await, "one\ntwo\n3");
        std::fs::write(workspace.join("end"), "").unwrap();
        execs.wait_until_ended().await;
        for _ in 0..2 {
            let result = assert_text(&app, "bash_output", id.clone(), "[exit code 4]").await;
            assert_eq!(result["state"], "exited");
        }
        assert_eq!(read().await, "one\ntwo\n3");
    }

    #[tokio::test]
    async fn calls_for_output_do_not_wait_for_each_other() {
        let state = test_state();
        let workspace = test_workspace(&state, "ns");
        let app = app(state);
        let id = start(&app, "until test -e end; do sleep 0.01; done").await;
        let with_wait = |seconds: u64| {
            let mut arguments = id.clone();
            arguments["wait_seconds"] = json!(seconds);
            arguments
        };
        let (long, short) = (with_wait(30), with_wait(0));
        let at_once = async {
            let answer = use_tool(&app, "bash_output", &short);
            let answer = timeout(Duration::from_secs(10), answer).await;
            std::fs::write(workspace.join("end"), "").unwrap();
            answer.expect("it waits for the other call")
        };
        // The long one is polled first, so it waits when the other one arrives.
        let long = use_tool(&app, "bash_output", &long);
        let (long, at_once) = tokio::join!(biased; long, at_once);
        assert_eq!(at_once["text"], "[still running]");
        assert_eq!(long["text"], "[exit code 0]");
    }

    #[tokio::test]
    async fn long_output_in_the_background_comes_in_parts() {
        let mut state = test_state();
        let execs = state.execs.clone();
        let app_with_room = app(state.clone());
        let id = start(&app_with_room, "for i in {1..100}; do printf 汉; done").await;
        execs.wait_until_ended().await;
        for text in [
            "汉".repeat(42) + "\n[more output, call again]",
            "汉".repeat(42) + "\n[more output, call again]",
            "汉".repeat(16) + "\n[exit code 0]",
            "[exit code 0]".to_string(),
        ] {
            assert_text(&app_with_room, "bash_output", id.clone(), &text).await;
        }

        state.execs = BackgroundExecs::new(ExecLimits {
            output_bytes: 100,
            ..Default::default()
        });
        let execs = state.execs.clone();
        let app = app(state);
        let id = start(&app, "head -c 1000 /dev/zero | tr '\\0' x").await;
        execs.wait_until_ended().await;
        let text = format!(
            "[916 bytes before this were lost]\n{}\n[exit code 0]",
            "x".repeat(84)
        );
        assert_text(&app, "bash_output", id, &text).await;
    }

    #[tokio::test]
    async fn background_commands_are_limited_and_can_be_stopped() {
        let mut state = test_state();
        let supervisor = CommandSupervisor::test_direct()
            .with_max_concurrent(3, Duration::from_millis(20))
            .with_max_per_namespace(1);
        state.bash_health = supervisor.health();
        state.command_supervisor = Some(supervisor);
        let app_with_limit = app(state.clone());
        let id = start(&app_with_limit, "sleep 1000").await;
        for background in [false, true] {
            let second = json!({"command": "true", "background": background});
            let answer = use_tool(&app_with_limit, "bash", &second).await;
            assert_eq!(answer["code"], "too_many_commands", "{answer}");
            // The model may have forgotten it.
            let text = answer["text"].as_str().unwrap();
            assert!(text.ends_with(id["exec_id"].as_str().unwrap()), "{text}");
        }

        let result = assert_text(&app_with_limit, "bash_stop", id.clone(), "Stopped.").await;
        assert_eq!(result["termination"], "stopped");
        assert_text(&app_with_limit, "bash_output", id, "[stopped on request]").await;

        state.execs = BackgroundExecs::new(ExecLimits {
            idle_timeout: Some(Duration::from_millis(100)),
            ..Default::default()
        });
        let execs = state.execs.clone();
        let app = app(state);
        let id = start(&app, "sleep 1000").await;
        execs.wait_until_ended().await;
        let text = "[stopped: nobody has asked for its output for too long]";
        assert_text(&app, "bash_output", id, text).await;
    }
}
