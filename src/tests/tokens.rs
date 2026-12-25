//! Tokens for one namespace.
use super::*;
use crate::{
    fetch_auth::{SigningKey, unix_seconds},
    http::{admin_routes, main_token_routes, namespace_routes},
    identity::NamespaceClaims,
};
use data_encoding::BASE64URL_NOPAD;
use serde_json::Value;
use std::time::SystemTime;

/// Has 32 bytes, the fewest that are enough to issue tokens.
const MAIN_TOKEN: &str = "a main token that is long enough";
const MAX_LIFETIME_SECS: i64 = 31_536_000;

fn state_with_token(token: &str) -> AppState {
    let mut state = test_state();
    state.auth = RuntimeAuth::Token(SecretString::new(token));
    state
}

/// The body is null if it is not JSON.
async fn send(app: &Router, token: &str, mut request: Request<Body>) -> (StatusCode, Value) {
    let authorization = format!("Bearer {token}").parse().unwrap();
    let headers = request.headers_mut();
    headers.insert(header::AUTHORIZATION, authorization);
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or_default())
}

/// The fields in `extra` are added to the required ones, or replace them.
async fn create(app: &Router, extra: Value) -> (StatusCode, Value) {
    let mut body = json!({"namespace": "ns", "expires_in_secs": 60});
    let fields = body.as_object_mut().unwrap();
    fields.extend(extra.as_object().unwrap().clone());
    send(app, MAIN_TOKEN, request_with_json("/v1/tokens", body)).await
}

async fn token_for_ns(app: &Router, fetch_policy: Option<&str>) -> String {
    let (status, body) = create(app, json!({"fetch_policy": fetch_policy})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["token"].as_str().unwrap().to_string()
}

/// These are the same for everybody and need no namespace.
pub(super) const WITHOUT_NAMESPACE: [&str; 3] = ["/v1/skills", "/v1/capabilities", "/v1/tools"];

/// A request that is complete, except for the namespace if there is none.
fn any_request(method: &str, path: &str, namespace: Option<&str>) -> Request<Body> {
    let mut body = match path {
        "/v1/bash" | "/v1/exec" => json!({"command": "exit 0"}),
        "/v1/exec/output" | "/v1/exec/stdin" | "/v1/exec/stop" => json!({"exec_id": "exec"}),
        "/v1/exec/list" | "/v1/reset" => json!({}),
        "/v1/edit" => json!({"path": "file", "old_string": "old", "new_string": "new"}),
        "/v1/grep" => json!({"pattern": "old"}),
        "/v1/move" => json!({"from": "file", "to": "moved"}),
        "/v1/tools/call" => json!({"name": "list"}),
        "/v1/write" => json!({"path": "file", "content": "old"}),
        "/mcp" => {
            let write = json!({"name": "write", "arguments": {"path": "file", "content": "old"}});
            json!({"id": 1, "method": "tools/call", "params": write})
        }
        _ => json!({"path": "file"}),
    };
    body["run_id"] = "run".into();
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .header("x-runtime-run-id", "run");
    if path == "/v1/write_bytes" {
        request = request.header("x-runtime-path", "file");
    }
    if let Some(namespace) = namespace {
        body["namespace"] = namespace.into();
        request = request.header("x-runtime-namespace", namespace);
    }
    request.body(Body::from(body.to_string())).unwrap()
}

fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or("ok")
}

#[tokio::test]
async fn every_endpoint_refuses_another_namespace() {
    let state = state_with_token(MAIN_TOKEN);
    let workspace = test_workspace(&state, "other");
    let app = app(state);
    let token = token_for_ns(&app, None).await;
    for (path, _) in namespace_routes() {
        let mut codes = Vec::new();
        for method in ["GET", "POST"] {
            let request = any_request(method, path, Some("other"));
            codes.push(code(&send(&app, &token, request).await.1).to_string());
        }
        let expected = if WITHOUT_NAMESPACE.contains(&path) {
            ["ok", "method_not_allowed"]
        } else {
            ["method_not_allowed", "forbidden"]
        };
        assert_eq!(codes, expected, "{path}");
    }
    assert!(!workspace.exists());
}

#[tokio::test]
async fn the_other_endpoints_need_another_token() {
    let mut state = state_with_token(MAIN_TOKEN);
    state.admin_token = Some(SecretString::new("admin"));
    let app = app(state);
    let token = token_for_ns(&app, None).await;
    for (routes, expected) in [
        (main_token_routes(), "forbidden"),
        (admin_routes(), "unauthorized"),
    ] {
        for (path, _) in routes {
            for method in ["GET", "POST"] {
                let request = any_request(method, path, Some("ns"));
                let (_, body) = send(&app, &token, request).await;
                assert_eq!(code(&body), expected, "{method} {path}");
            }
        }
    }
}

#[tokio::test]
async fn expired_changed_and_foreign_tokens_are_refused_everywhere() {
    let issue = |key: &SigningKey, namespace: &str, expires_in_secs: i64| {
        let claims = NamespaceClaims {
            namespace: namespace.to_string(),
            fetch_policy: None,
            expires_at: unix_seconds(SystemTime::now()).unwrap() + expires_in_secs,
        };
        key.issue_token(&claims).expose_secret().to_string()
    };
    // Another label would end all tokens that are in use.
    let label = b"agent-runtime namespace token";
    let main_key = SigningKey::new(MAIN_TOKEN).unwrap();
    let key = main_key.derive(label);
    let other_key = SigningKey::new("another main token that is long enough");
    let other_key = other_key.unwrap().derive(label);

    let valid = issue(&key, "ns", 60);
    let (signed, signature) = valid.rsplit_once('.').unwrap();
    let foreign = issue(&other_key, "other", 60);
    let (foreign_claims, _) = foreign.rsplit_once('.').unwrap();
    let unsigned = BASE64URL_NOPAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let (_, claims) = signed.split_once('.').unwrap();
    let invalid = [
        ("expired", issue(&key, "ns", 0)),
        ("other claims", format!("{foreign_claims}.{signature}")),
        ("no signature", format!("{signed}.")),
        ("no algorithm", format!("{unsigned}.{claims}.")),
        ("cut off", valid[..valid.len() - 1].to_string()),
        ("signed with the main token", issue(&main_key, "ns", 60)),
        (
            "issued with another main token",
            issue(&other_key, "ns", 60),
        ),
    ];

    let app = app(state_with_token(MAIN_TOKEN));
    for (path, _) in [namespace_routes(), main_token_routes()].concat() {
        for (problem, token) in &invalid {
            for method in ["GET", "POST"] {
                let request = any_request(method, path, Some("ns"));
                let (status, body) = send(&app, token, request).await;
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "{problem}: {method} {path}"
                );
                assert_eq!(body["error"], "unauthorized", "{problem}");
            }
        }
    }
    let request = any_request("POST", "/v1/stat", Some("ns"));
    let (status, body) = send(&app, &valid, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn only_the_token_can_replace_the_namespace() {
    let state = state_with_token(MAIN_TOKEN);
    let root = state.workspace_root.clone();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let token = token_for_ns(&app, None).await;
    let paths = namespace_routes().into_iter().map(|(path, _)| path);
    let paths = paths.filter(|path| !WITHOUT_NAMESPACE.contains(path));
    for path in paths.clone() {
        let request = any_request("POST", path, None);
        let (status, body) = send(&app, MAIN_TOKEN, request).await;
        let (expected, text) = match path {
            "/v1/write_bytes" => (StatusCode::BAD_REQUEST, "header x-runtime-namespace"),
            "/mcp" => (StatusCode::OK, "header x-runtime-namespace"),
            _ => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "missing field `namespace`",
            ),
        };
        assert_eq!(status, expected, "{path}: {body}");
        assert!(body["error"].to_string().contains(text), "{path}");
    }
    assert!(!root.join(hash("")).exists() && !workspace.exists());

    for path in paths {
        let (status, body) = send(&app, &token, any_request("POST", path, None)).await;
        let refused = ["forbidden", "invalid_body", "invalid_argument"];
        assert!(!refused.contains(&code(&body)), "{path}: {body}");
        if path == "/v1/write_bytes" || path == "/v1/write" {
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            assert!(workspace.join("file").exists(), "{path}");
        }
    }
}

#[tokio::test]
async fn commands_get_the_fetch_policy_of_the_token() {
    let mut state = state_with_token(MAIN_TOKEN);
    state.fetch_proxy = state.fetch_proxy.with_policy("default");
    let marker = test_workspace(&state, "ns").join("marker");
    let mut without_fetch = state.clone();
    without_fetch.fetch_proxy = RuntimeFetchProxy::disabled(state.workspace_budget.clone());
    let (app, app_without_fetch) = (app(state), app(without_fetch));
    let request = |path: &str, policy: Option<&str>| {
        let command = "echo ran > marker";
        let body = json!({"run_id": "run", "command": command, "fetch_policy": policy});
        request_with_json(path, body)
    };
    for (of_token, requested, applied) in [
        (None, None, "default"),
        (None, Some("default"), "default"),
        (None, Some("none"), "none"),
        (Some("code-host"), None, "code-host"),
        (Some("code-host"), Some("code-host"), "code-host"),
        (Some("code-host"), Some("none"), "none"),
        (Some("none"), None, "none"),
    ] {
        let token = token_for_ns(&app, of_token).await;
        let (_, body) = send(&app, &token, request("/v1/bash", requested)).await;
        assert_eq!(body["fetch_policy"], applied, "{of_token:?} {requested:?}");
        std::fs::remove_file(&marker).unwrap();
    }
    // The same requests work in a deployment without fetch.
    let token = token_for_ns(&app, Some("code-host")).await;
    let repeated = request("/v1/bash", Some("code-host"));
    let (_, body) = send(&app_without_fetch, &token, repeated).await;
    assert_eq!(body["fetch_policy"], "none", "{body}");
    std::fs::remove_file(&marker).unwrap();

    for (of_token, requested, allowed) in [
        (None, "code-host", "default"),
        (Some("code-host"), "default", "code-host"),
        (Some("none"), "default", "none"),
    ] {
        let token = token_for_ns(&app, of_token).await;
        for path in ["/v1/bash", "/v1/exec"] {
            let (status, body) = send(&app, &token, request(path, Some(requested))).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
            let text = format!("the token is for the fetch policy {allowed}");
            assert_eq!(
                body,
                json!({"error": text, "code": "forbidden", "retryable": false})
            );
        }
    }
    assert!(!marker.exists());
}

#[tokio::test]
async fn tools_follow_the_fetch_policy_of_the_token() {
    let app = app(state_with_token(MAIN_TOKEN));
    let token = token_for_ns(&app, Some("none")).await;
    for (token, has_network) in [(MAIN_TOKEN, true), (&*token, false)] {
        let (_, body) = send(&app, token, get_request("/v1/tools")).await;
        let bash = body["tools"][0]["description"].as_str().unwrap();
        assert_eq!(!bash.contains("There is no network."), has_network);
    }
    let request = |policy: Option<&str>| {
        let arguments = json!({"command": "exit 0"});
        let body = json!({"run_id": "run", "name": "bash", "arguments": arguments, "fetch_policy": policy});
        request_with_json("/v1/tools/call", body)
    };
    let (_, body) = send(&app, &token, request(None)).await;
    assert_eq!(body["result"]["fetch_policy"], "none", "{body}");

    for request in [
        get_request("/v1/tools?fetch_policy=public"),
        request(Some("public")),
    ] {
        let (status, body) = send(&app, &token, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], "forbidden");
    }
}

#[tokio::test]
async fn mcp_clients_get_namespace_and_policy_from_the_token() {
    let state = state_with_token(MAIN_TOKEN);
    let file = test_workspace(&state, "ns").join("file");
    let app = app(state);
    let token = token_for_ns(&app, Some("none")).await;
    let (_, body) = send(&app, &token, any_request("POST", "/mcp", None)).await;
    assert_eq!(body["result"]["isError"], false, "{body}");
    assert!(file.exists());

    let request = |method: &str, params: Value| {
        let body = json!({"id": 1, "method": method, "params": params});
        request_with_json("/mcp", body)
    };
    let (_, body) = send(&app, &token, request("tools/list", json!({}))).await;
    let bash = body["result"]["tools"][0]["description"].as_str().unwrap();
    assert!(bash.contains("There is no network."));

    let bash = json!({"name": "bash", "arguments": {"command": "exit 0"}});
    let mut request = request("tools/call", bash);
    let headers = request.headers_mut();
    headers.insert("x-runtime-fetch-policy", "public".parse().unwrap());
    let (_, body) = send(&app, &token, request).await;
    let text = &body["result"]["content"][0]["text"];
    assert_eq!(text, "the token is for the fetch policy none");
}

#[tokio::test]
async fn commands_do_not_get_the_secrets_of_the_operator() {
    let mut state = state_with_token(MAIN_TOKEN);
    let skill = state.skills_root.as_ref().unwrap().join("global");
    std::fs::create_dir(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "# Global\nExample skill.").unwrap();
    std::fs::write(skill.join(".env"), "API_KEY=of-the-operator\n").unwrap();
    state.skill_snapshot = skills::FrozenSkillSnapshot::load(state.skills_root.as_deref()).unwrap();
    let sha256 = state.skill_snapshot.snapshot().skills[0].sha256.clone();
    let app = app(state);
    let token = token_for_ns(&app, None).await;
    let own = json!({"source": "inline", "name": "own", "env": {"OTHER": "1"}});
    let global = json!({"source": "runtime-global", "name": "global", "skill_sha256": sha256});
    let request = |path: &str, layers: Value| {
        let command = if cfg!(windows) {
            "echo %API_KEY%"
        } else {
            "echo $API_KEY"
        };
        let body = json!({"command": command, "bash_env_version": 1, "skill_env": layers});
        request_in_ns(path, body)
    };

    let layers = json!([own, global]);
    let (_, body) = send(&app, MAIN_TOKEN, request("/v1/bash", layers.clone())).await;
    assert_eq!(body["stdout"].as_str().unwrap().trim(), "of-the-operator");
    for path in ["/v1/bash", "/v1/exec"] {
        let (status, body) = send(&app, &token, request(path, layers.clone())).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        assert_eq!(body["code"], "forbidden");
        assert!(body["error"].as_str().unwrap().contains("runtime-global"));
    }
    let (status, body) = send(&app, &token, request("/v1/bash", json!([own]))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_short_main_token_cannot_issue_others() {
    let short = &MAIN_TOKEN[1..];
    for state in [state_with_token(short), test_state()] {
        let app = app(state);
        let request = json!({"namespace": "ns", "expires_in_secs": 60});
        let request = request_with_json("/v1/tokens", request);
        let (status, body) = send(&app, short, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "tokens for one namespace need an AGENT_RUNTIME_TOKEN of at least 32 bytes"
        );
        let request = any_request("POST", "/v1/stat", Some("ns"));
        assert_eq!(send(&app, short, request).await.0, StatusCode::OK);
    }
}

#[tokio::test]
async fn token_requests_are_checked() {
    let app = app(state_with_token(MAIN_TOKEN));
    for (extra, code, text) in [
        (json!({"namespace": " "}), "invalid_argument", "namespace"),
        (
            json!({"namespace": "n".repeat(257)}),
            "invalid_argument",
            "namespace",
        ),
        (json!({"namespace": null}), "invalid_body", "`namespace`"),
        (
            json!({"expires_in_secs": 0}),
            "invalid_argument",
            "between 1 and 31536000",
        ),
        (
            json!({"expires_in_secs": MAX_LIFETIME_SECS + 1}),
            "invalid_argument",
            "between 1 and 31536000",
        ),
        (
            json!({"fetch_policy": "a b"}),
            "invalid_argument",
            "fetch_policy",
        ),
        (json!({"run_id": "run"}), "invalid_body", "`run_id`"),
    ] {
        let (_, body) = create(&app, extra.clone()).await;
        assert_eq!(body["code"], code, "{extra}: {body}");
        assert!(body["error"].as_str().unwrap().contains(text), "{body}");
    }

    let now = || unix_seconds(SystemTime::now()).unwrap();
    let start = now();
    let (_, body) = create(&app, json!({"expires_in_secs": MAX_LIFETIME_SECS})).await;
    let expires_at = body["expires_at"].as_i64().unwrap();
    assert!((start..=now()).contains(&(expires_at - MAX_LIFETIME_SECS)));
}

#[tokio::test]
async fn the_trace_has_the_namespace_that_applied_and_no_token() {
    let state = state_with_token(MAIN_TOKEN);
    let path = state.trace_sink.path().to_path_buf();
    let app = app(state);
    let token = token_for_ns(&app, None).await;
    for path in ["/v1/write", "/v1/bash"] {
        let request = any_request("POST", path, None);
        assert_eq!(send(&app, &token, request).await.0, StatusCode::OK);
    }
    let trace = std::fs::read_to_string(path).unwrap();
    let records = trace.lines().map(serde_json::from_str::<Value>);
    let records = records.collect::<Result<Vec<_>, _>>().unwrap();
    for (record, op) in records.iter().zip(["create_token", "write", "bash"]) {
        assert_eq!(record["op"], op);
        assert_eq!(record["namespace_hash"], hash("ns"), "{op}");
    }
    assert_eq!(records.len(), 3);
    assert!(!trace.contains(&token));
}
