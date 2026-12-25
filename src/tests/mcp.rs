//! The tools over the Model Context Protocol: `/mcp`.
use super::*;
use serde_json::Value;

/// A request of the versions that start with `initialize`.
fn legacy(method: &str, params: Value) -> Request<Body> {
    let body = json!({"jsonrpc": "2.0", "id": "id-1", "method": method, "params": params});
    with_header(request_with_json("/mcp", body), "x-runtime-namespace", "ns")
}

/// A request of the version 2026-07-28.
fn modern(method: &str, mut params: Value) -> Request<Body> {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let name = params["name"].as_str().map(str::to_string);
    let request = legacy(method, params);
    let request = with_header(request, "mcp-protocol-version", "2026-07-28");
    let request = with_header(request, "mcp-method", method);
    match name {
        Some(name) => with_header(request, "mcp-name", &name),
        None => request,
    }
}

fn with_header(mut request: Request<Body>, name: &'static str, value: &str) -> Request<Body> {
    request.headers_mut().insert(name, value.parse().unwrap());
    request
}

fn call_tool(name: &str, arguments: Value) -> Value {
    json!({"name": name, "arguments": arguments})
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    (response.status(), error_body(response).await)
}

async fn result(app: &Router, request: Request<Body>) -> Value {
    let (status, mut answer) = send(app, request).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let result = answer.as_object_mut().unwrap().remove("result");
    assert_eq!(answer, json!({"jsonrpc": "2.0", "id": "id-1"}));
    result.unwrap()
}

async fn assert_error(app: &Router, request: Request<Body>, status: u16, code: i32) -> Value {
    let (actual, mut answer) = send(app, request).await;
    let error = answer["error"].take();
    assert_eq!((actual.as_u16(), &error["code"]), (status, &json!(code)));
    assert_eq!(
        answer,
        json!({"jsonrpc": "2.0", "id": "id-1", "error": null})
    );
    error
}

fn server() -> Value {
    json!({"name": "agent-runtime", "version": env!("CARGO_PKG_VERSION")})
}

/// What version 2026-07-28 adds to a result.
fn completed(mut result: Value) -> Value {
    result["resultType"] = json!("complete");
    result["_meta"] = json!({"io.modelcontextprotocol/serverInfo": server()});
    result
}

#[tokio::test]
async fn older_clients_start_with_a_handshake() {
    let app = app(test_state());
    for (requested, version) in [
        (json!("2025-03-26"), "2025-03-26"),
        (json!("2025-06-18"), "2025-06-18"),
        (json!("2025-11-25"), "2025-11-25"),
        // It has no handshake.
        (json!("2026-07-28"), "2025-11-25"),
        (json!("2024-11-05"), "2025-11-25"),
        (json!(null), "2025-11-25"),
    ] {
        let params = json!({"protocolVersion": requested, "capabilities": {}});
        let mut request = legacy("initialize", params);
        // It is not needed yet, but some clients send it.
        if let Some(requested) = requested.as_str() {
            request = with_header(request, "mcp-protocol-version", requested);
        }
        let expected = json!({
            "protocolVersion": version,
            "capabilities": {"tools": {}},
            "serverInfo": server(),
        });
        assert_eq!(result(&app, request).await, expected);

        let body = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let request = request_with_json("/mcp", body);
        let request = with_header(request, "mcp-protocol-version", version);
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());

        let ping = with_header(legacy("ping", json!({})), "mcp-protocol-version", version);
        let ping = with_header(ping, "mcp-session-id", "of another server");
        assert_eq!(result(&app, ping).await, json!({}));
    }
}

#[tokio::test]
async fn the_newest_version_needs_no_handshake() {
    let app = app(test_state());
    let mut expected = completed(json!({
        "supportedVersions": ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"],
        "capabilities": {"tools": {}},
    }));
    expected["ttlMs"] = json!(300_000);
    expected["cacheScope"] = json!("private");
    let discover = modern("server/discover", json!({}));
    assert_eq!(result(&app, discover).await, expected);
}

#[tokio::test]
async fn both_generations_get_the_same_tools_as_rest_clients() {
    for (timeout, shown) in [(5, 5), (120, 50)] {
        let mut state = test_state();
        state.command_timeout = Duration::from_secs(shown);
        let (_, mut expected) = get(&app(state.clone()), "/v1/tools").await;
        for tool in expected["tools"].as_array_mut().unwrap() {
            let schema = tool.as_object_mut().unwrap().remove("input_schema");
            tool["inputSchema"] = schema.unwrap();
        }
        state.command_timeout = Duration::from_secs(timeout);
        let app = app(state);
        assert_eq!(
            result(&app, legacy("tools/list", json!({}))).await,
            expected
        );

        let mut expected = completed(expected);
        expected["ttlMs"] = json!(300_000);
        expected["cacheScope"] = json!("private");
        assert_eq!(
            result(&app, modern("tools/list", json!({}))).await,
            expected
        );
    }
}

#[tokio::test]
async fn both_generations_get_the_text_of_a_tool() {
    let app = app(test_state());
    for (name, arguments, is_error) in [
        ("write", json!({"path": "a.txt", "content": "text"}), false),
        ("read", json!({"path": "a.txt"}), false),
        ("list", json!(null), false),
        ("read", json!({"path": "missing"}), true),
        ("read", json!({"file": "a.txt"}), true),
    ] {
        let params = call_tool(name, arguments);
        let (_, answer) = call(&app, "/v1/tools/call", params.clone()).await;
        assert_eq!(answer["is_error"], is_error, "{answer}");
        let content = json!([{"type": "text", "text": answer["text"]}]);
        let expected = json!({"content": content, "isError": is_error});
        let answer = result(&app, legacy("tools/call", params.clone())).await;
        assert_eq!(answer, expected);
        let answer = result(&app, modern("tools/call", params)).await;
        assert_eq!(answer, completed(expected));
    }
}

#[tokio::test]
async fn errors_that_the_model_cannot_solve_are_results_too() {
    let mut state = test_state();
    state.workspace_budget = WorkspaceBudget::with_capacity_probe(
        &state.workspace_root,
        1024,
        std::sync::Arc::new(|_: &Path| Ok(3)),
    )
    .unwrap();
    state.bash_health.latch_enforcement_failure("test");
    let app = app(state);
    for (name, arguments, code) in [
        (
            "write",
            json!({"path": "a", "content": "text"}),
            "disk_full",
        ),
        ("bash", json!({"command": "exit 0"}), "bash_unavailable"),
    ] {
        let params = call_tool(name, arguments);
        let (status, error) = call(&app, "/v1/tools/call", params.clone()).await;
        assert!(status.is_server_error());
        assert_eq!(error["code"], code);
        let content = json!([{"type": "text", "text": error["error"]}]);
        assert_eq!(
            result(&app, legacy("tools/call", params)).await,
            json!({"content": content, "isError": true})
        );
        let metrics = app.clone().oneshot(get_request("/metrics")).await.unwrap();
        let metrics = to_bytes(metrics.into_body(), usize::MAX).await.unwrap();
        let sample = format!(r#"agent_runtime_requests_total{{op="mcp",code="{code}"}} 1"#);
        assert!(String::from_utf8_lossy(&metrics).contains(&sample));
    }
}

#[tokio::test]
async fn unknown_methods_and_tools_are_errors_of_the_protocol() {
    let app = app(test_state());
    assert_error(&app, legacy("resources/list", json!({})), 200, -32601).await;
    assert_error(&app, legacy("server/discover", json!({})), 200, -32601).await;
    assert_error(&app, modern("resources/list", json!({})), 404, -32601).await;
    assert_error(&app, modern("ping", json!({})), 404, -32601).await;
    assert_error(&app, legacy("tools/call", json!({})), 200, -32602).await;
    for params in [
        call_tool("Bash", json!({})),
        // An array instead of an object.
        call_tool("list", json!([])),
    ] {
        let request = legacy("tools/call", params.clone());
        assert_error(&app, request, 200, -32602).await;
        assert_error(&app, modern("tools/call", params), 200, -32602).await;
    }
    let metrics = app.oneshot(get_request("/metrics")).await.unwrap();
    let metrics = to_bytes(metrics.into_body(), usize::MAX).await.unwrap();
    let sample = r#"agent_runtime_requests_total{op="mcp",code="invalid_argument"} 9"#;
    assert!(String::from_utf8_lossy(&metrics).contains(sample));
}

#[tokio::test]
async fn bodies_that_are_no_message_are_refused() {
    let app = app(test_state());
    let request = |body: &str| {
        let mut request = legacy("ping", json!({}));
        *request.body_mut() = Body::from(body.to_string());
        request
    };
    let ping = r#"{"jsonrpc": "2.0", "id": 1, "method": "ping"}"#;
    for (body, code) in [
        ("{", -32700),
        (&format!("[{ping}]"), -32600),
        (&format!("[{ping}, {ping}]"), -32600),
        (r#"{"jsonrpc": "2.0", "id": 1, "result": {}}"#, -32600),
    ] {
        let (status, answer) = send(&app, request(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(answer["error"]["code"], code, "{body}");
        // The id is unknown.
        assert!(answer.get("id").is_none(), "{answer}");
    }
    let (_, answer) = send(&app, request(ping)).await;
    assert_eq!(answer, json!({"jsonrpc": "2.0", "id": 1, "result": {}}));

    let request = with_header(request(ping), "content-type", "text/plain");
    let (status, answer) = send(&app, request).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(answer["code"], "unsupported_media_type");
}

#[tokio::test]
async fn invalid_requests_do_not_run_a_tool() {
    let state = test_state();
    let file = test_workspace(&state, "ns").join("file");
    let app = app(state);
    let write = |jsonrpc: Option<Value>, id: Option<Value>| {
        let params = call_tool("write", json!({"path": "file", "content": "text"}));
        let mut body = json!({"method": "tools/call", "params": params});
        for (name, value) in [("jsonrpc", jsonrpc), ("id", id)] {
            if let Some(value) = value {
                body[name] = value;
            }
        }
        with_header(request_with_json("/mcp", body), "x-runtime-namespace", "ns")
    };
    let version = || Some(json!("2.0"));
    for (jsonrpc, id) in [
        (None, Some(json!(1))),
        (Some(json!("1.0")), Some(json!(1))),
        (Some(json!(2.0)), Some(json!(1))),
        (None, None),
        (version(), Some(json!(null))),
        (version(), Some(json!({}))),
        (version(), Some(json!([1]))),
        (version(), Some(json!(true))),
        (version(), Some(json!(1.5))),
    ] {
        let case = format!("{jsonrpc:?} {id:?}");
        let (status, answer) = send(&app, write(jsonrpc, id)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{case}");
        assert_eq!(answer["error"]["code"], -32600, "{case}");
        assert!(!file.exists(), "{case}");
    }
    // A notification has no answer, so it cannot call a tool.
    let response = app.clone().oneshot(write(version(), None)).await.unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(!file.exists());

    for id in [json!(-1), json!("")] {
        let (status, answer) = send(&app, write(version(), Some(id.clone()))).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["id"], id);
        assert!(file.exists());
    }
}

#[tokio::test]
async fn headers_have_to_repeat_the_body() {
    let app = app(test_state());
    let request = || modern("tools/call", call_tool("list", json!({})));
    for (name, value) in [
        ("mcp-protocol-version", "2025-11-25"),
        ("mcp-method", "tools/list"),
        ("mcp-name", "write"),
        ("mcp-name", "=?base64?d3JpdGU=?="),
    ] {
        assert_error(&app, with_header(request(), name, value), 400, -32020).await;
        let mut without = request();
        without.headers_mut().remove(name);
        assert_error(&app, without, 400, -32020).await;
    }
    let encoded = with_header(request(), "mcp-name", "=?base64?bGlzdA==?=");
    assert_eq!(result(&app, encoded).await["isError"], false);
}

#[tokio::test]
async fn every_request_names_a_version_that_the_server_supports() {
    let app = app(test_state());
    // Older clients only send the header.
    let request = with_header(
        legacy("ping", json!({})),
        "mcp-protocol-version",
        "2024-11-05",
    );
    let error = assert_error(&app, request, 400, -32022).await;
    let supported = ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];
    let data = json!({"supported": supported, "requested": "2024-11-05"});
    assert_eq!(error["data"], data);

    for missing in ["protocolVersion", "clientCapabilities"] {
        let mut meta = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let name = format!("io.modelcontextprotocol/{missing}");
        meta.as_object_mut().unwrap().remove(&name);
        let request = legacy("tools/list", json!({"_meta": meta}));
        let request = with_header(request, "mcp-protocol-version", "2026-07-28");
        let request = with_header(request, "mcp-method", "tools/list");
        assert_error(&app, request, 400, -32602).await;
    }
}

#[tokio::test]
async fn the_headers_say_what_the_host_program_decides() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let trace = state.trace_sink.path().to_path_buf();
    let app = app(state);
    let write = || {
        let arguments = json!({"path": "file", "content": ""});
        legacy("tools/call", call_tool("write", arguments))
    };
    assert_eq!(result(&app, write()).await["isError"], false);
    assert!(workspace.join("file").exists());
    result(&app, with_header(write(), "x-runtime-run-id", "run")).await;
    let trace = std::fs::read_to_string(trace).unwrap();
    let runs = trace.lines().map(|line| {
        let record = serde_json::from_str::<Value>(line).unwrap();
        record["run_id_hash"].as_str().unwrap().to_string()
    });
    assert_eq!(runs.collect::<Vec<_>>(), [hash("mcp"), hash("run")]);

    for (policy, has_network) in [("none", false), ("code-host", true)] {
        let request = legacy("tools/list", json!({}));
        let request = with_header(request, "x-runtime-fetch-policy", policy);
        let result = result(&app, request).await;
        let bash = result["tools"][0]["description"].as_str().unwrap();
        assert_eq!(!bash.contains("There is no network."), has_network);
    }
    // Commands get the policy, too.
    let request = legacy(
        "tools/call",
        call_tool("bash", json!({"command": "exit 0"})),
    );
    let request = with_header(request, "x-runtime-fetch-policy", "a b");
    assert_eq!(result(&app, request).await["isError"], true);
}

#[tokio::test]
async fn wrong_headers_are_explained() {
    let app = app(test_state());
    for (name, value, text) in [
        (
            "x-runtime-namespace",
            " ",
            "missing required header x-runtime-namespace",
        ),
        (
            "x-runtime-policy",
            "none",
            "unknown header x-runtime-policy",
        ),
        (
            "x-runtime-fetch-policy",
            "",
            "fetch_policy must consist of at most 64 letters, digits, '-', '_' or '.'",
        ),
    ] {
        for request in [legacy, modern] {
            let request = with_header(request("tools/list", json!({})), name, value);
            // Clients often do not show the text of an answer with another status.
            let error = assert_error(&app, request, 200, -32600).await;
            assert_eq!(error["message"], text);
        }
    }
}

#[tokio::test]
async fn web_pages_of_other_hosts_are_refused() {
    let app = app(test_state());
    for (origin, host, is_allowed) in [
        ("http://localhost:3000", "localhost:8080", true),
        ("https://Runtime.example", "runtime.example", true),
        ("http://[::1]:3000", "[::1]:8080", true),
        ("http://localhost.example", "localhost:8080", false),
        ("https://other.example", "runtime.example", false),
        ("null", "localhost:8080", false),
        ("", "localhost:8080", false),
    ] {
        let request = with_header(legacy("ping", json!({})), "origin", origin);
        let (status, answer) = send(&app, with_header(request, "host", host)).await;
        if is_allowed {
            assert_eq!(answer["result"], json!({}), "{origin}");
        } else {
            assert_eq!(status, StatusCode::FORBIDDEN, "{origin}");
            assert_eq!(answer["code"], "forbidden", "{origin}");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn commands_end_before_clients_give_up() {
    let mut state = test_state();
    state.command_timeout = Duration::from_secs(120);
    let started = test_workspace(&state, "ns").join("started");
    let app = app(state);
    let arguments = json!({"command": "touch started; exec sleep 1000", "timeout_seconds": 100});
    let request = legacy("tools/call", call_tool("bash", arguments));
    let skip_50_seconds = async {
        wait_until("the command starts", || started.exists()).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(50)).await;
        tokio::time::resume();
    };
    let (result, ()) = tokio::join!(result(&app, request), skip_50_seconds);
    assert_eq!(result["content"][0]["text"], "[stopped after 50 seconds]");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn closing_the_connection_ends_the_command() {
    let state = test_state();
    let pid_file = test_workspace(&state, "ns").join("pid");
    let command = "echo $$ > pid.tmp; mv pid.tmp pid; exec sleep 30";
    let params = call_tool("bash", json!({"command": command}));
    let request = tokio::spawn(app(state).oneshot(legacy("tools/call", params)));
    wait_until("the command starts", || pid_file.exists()).await;
    request.abort();
    assert_background_process_exits(&pid_file).await;
}
