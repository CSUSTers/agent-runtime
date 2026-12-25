//! Compares docs/openapi.yaml with the code.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

type Operations = BTreeMap<String, serde_json::Value>;

const METHODS: [&str; 5] = ["get", "post", "put", "patch", "delete"];

fn document() -> serde_json::Value {
    serde_saphyr::from_str(include_str!("../../docs/openapi.yaml")).unwrap()
}

fn paths(document: &serde_json::Value) -> BTreeMap<String, Operations> {
    serde_json::from_value(document["paths"].clone()).unwrap()
}

#[tokio::test]
async fn openapi_lists_every_endpoint_and_method() {
    let document = document();
    let documented = paths(&document);
    let routes = [
        crate::http::namespace_routes(),
        crate::http::main_token_routes(),
        crate::http::public_routes(),
        crate::http::admin_routes(),
    ]
    .concat();
    assert_eq!(
        documented
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        routes.iter().map(|(path, _)| *path).collect()
    );

    let mut state = test_state();
    state.admin_token = Some(SecretString::new("admin"));
    let app = app(state);
    for (path, operations) in documented {
        for method in METHODS {
            let request = Request::builder()
                .method(method.to_uppercase().as_str())
                .uri(&path)
                .header("authorization", "Bearer admin")
                .body(Body::empty())
                .unwrap();
            let status = app.clone().oneshot(request).await.unwrap().status();
            assert_eq!(
                status != StatusCode::METHOD_NOT_ALLOWED,
                operations.contains_key(method),
                "{method} {path}: {status}"
            );
        }
    }
}

fn resolve<'a>(
    document: &'a serde_json::Value,
    schema: &'a serde_json::Value,
) -> &'a serde_json::Value {
    match schema["$ref"].as_str() {
        Some(reference) => document.pointer(&reference[1..]).unwrap(),
        None => schema,
    }
}

/// The required fields of a request, each with a value of the right type.
fn required_fields(
    document: &serde_json::Value,
    schema: &serde_json::Value,
) -> serde_json::Map<String, serde_json::Value> {
    let schema = resolve(document, schema);
    let mut fields = serde_json::Map::new();
    for part in schema["allOf"].as_array().into_iter().flatten() {
        fields.extend(required_fields(document, part));
    }
    for name in schema["required"].as_array().into_iter().flatten() {
        let name = name.as_str().unwrap();
        let is_number = schema["properties"][name]["type"] == "integer";
        let value = if is_number { json!(1) } else { json!("x") };
        fields.insert(name.to_string(), value);
    }
    fields
}

#[tokio::test]
async fn every_json_endpoint_refuses_unknown_fields() {
    let document = document();
    let mut state = test_state();
    state.admin_token = Some(SecretString::new("admin"));
    let app = app(state);
    let (longest, too_long) = ("a".repeat(64), "a".repeat(65));
    for (path, operations) in paths(&document) {
        // Its protocol has fields that the runtime does not need.
        if path == "/mcp" {
            continue;
        }
        let Some(operation) = operations.get("post") else {
            continue;
        };
        let content = &operation["requestBody"]["content"];
        let Some(json) = content.get("application/json") else {
            assert_eq!(path, "/v1/write_bytes");
            continue;
        };
        let body = required_fields(&document, &json["schema"]);
        let is_command = body.contains_key("command") || path == "/v1/tools/call";
        for (field, is_name) in [
            ("New_field1", true),
            // Only other endpoints know it.
            (if is_command { "usage" } else { "env" }, true),
            (longest.as_str(), true),
            (too_long.as_str(), false),
            ("my-secret", false),
            ("a`, expected `b", false),
            ("", false),
        ] {
            let mut body = body.clone();
            body.insert(field.to_string(), json!("my-secret"));
            let mut request = request_with_json(&path, body.into());
            let token = "Bearer admin".parse().unwrap();
            request.headers_mut().insert(header::AUTHORIZATION, token);
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), 422, "{path} {field}");
            let error = if is_name {
                format!("unknown field `{field}`")
            } else {
                "request body has an unknown field".to_string()
            };
            assert_eq!(
                error_body(response).await,
                json!({"error": error, "code": "invalid_body", "retryable": false}),
                "{path}"
            );
        }
    }
}

#[test]
fn openapi_tells_which_token_an_endpoint_needs() {
    let names = |routes: Vec<crate::http::Route>| {
        routes.into_iter().map(|(path, _)| path).collect::<Vec<_>>()
    };
    let public = names(crate::http::public_routes());
    let admin = names(crate::http::admin_routes());
    let main_token = names(crate::http::main_token_routes());
    for (path, operations) in paths(&document()) {
        let path = path.as_str();
        for operation in operations.values() {
            let security = if public.contains(&path) {
                Some(json!([]))
            } else if admin.contains(&path) {
                Some(json!([{"adminToken": []}]))
            } else if main_token.contains(&path) {
                Some(json!([{"token": []}]))
            } else {
                None
            };
            assert_eq!(operation.get("security"), security.as_ref(), "{path}");
            let responses = &operation["responses"];
            assert_eq!(
                responses.get("401").is_none(),
                public.contains(&path),
                "{path}"
            );
            // The list of tools depends on the fetch policy, and a token can be for another one.
            let without = public.contains(&path)
                || admin.contains(&path)
                || tokens::WITHOUT_NAMESPACE.contains(&path) && path != "/v1/tools";
            let codes = responses["403"]["description"].as_str().unwrap_or_default();
            assert_eq!(codes.contains("`forbidden`"), !without, "{path}");
        }
    }
}

#[test]
fn openapi_lists_every_error_code_with_its_status() {
    let document = document();
    let codes = ErrorCode::ALL
        .iter()
        .map(|code| (code.as_str(), code.status().as_u16().to_string()))
        .collect::<BTreeMap<_, _>>();
    let listed: BTreeSet<String> =
        serde_json::from_value(document["components"]["schemas"]["ErrorCode"]["enum"].clone())
            .unwrap();
    assert_eq!(
        listed.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        codes.keys().copied().collect()
    );

    // These belong to no endpoint. The 401 of every endpoint is a shared response.
    let mut used = BTreeSet::from(["route_not_found", "method_not_allowed", "unauthorized"]);
    for (path, operations) in paths(&document) {
        for operation in operations.values() {
            for (status, response) in operation["responses"].as_object().unwrap() {
                if response["$ref"] != "#/components/responses/Error" {
                    continue;
                }
                let description = response["description"].as_str().unwrap();
                for code in description.split(", ") {
                    let code = code.trim_matches('`');
                    let (code, expected) = codes
                        .get_key_value(code)
                        .unwrap_or_else(|| panic!("{path} {status}: unknown code {code}"));
                    assert_eq!(status, expected, "{path}: {code}");
                    used.insert(code);
                }
            }
        }
    }
    let unused = codes
        .keys()
        .filter(|code| !used.contains(**code))
        .collect::<Vec<_>>();
    assert!(unused.is_empty(), "no endpoint returns {unused:?}");
}

#[test]
fn api_md_tells_which_errors_are_retryable() {
    let documented = include_str!("../../docs/api.md")
        .lines()
        .filter_map(|line| {
            let mut cells = line.split(" | ");
            let (codes, retryable) = (cells.next()?, cells.nth(1)?);
            let retryable = match retryable {
                "`true`" => true,
                "`false`" => false,
                _ => return None,
            };
            Some((codes, retryable))
        })
        .flat_map(|(codes, retryable)| codes.split('`').map(move |code| (code, retryable)))
        .collect::<BTreeMap<_, _>>();
    for code in ErrorCode::ALL {
        let name = match code.as_str() {
            name if name.starts_with("runtime_env_") => "runtime_env_*",
            name => name,
        };
        assert_eq!(documented.get(name), Some(&code.is_retryable()), "{name}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn openapi_lists_every_capability() {
    let config = crate::config::RuntimeConfig::from_env(|name| {
        let value = match name {
            "AGENT_RUNTIME_TOKEN" => "token",
            "AGENT_RUNTIME_WORKSPACE_MAX_BYTES" => "1000",
            "AGENT_RUNTIME_NAMESPACE_MAX_BYTES" => "100",
            "AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE" => "2",
            "AGENT_RUNTIME_CGROUP_MODE" => "delegated",
            "AGENT_RUNTIME_FETCH_ENABLED" => "true",
            "AGENT_FETCH_SOCKET" => "/run/fetch.sock",
            "AGENT_FETCH_HMAC_KEY_FILE" => "/run/hmac.key",
            "AGENT_FETCH_POLICY_VERSION" => "1",
            _ => return None,
        };
        Some(value.to_string())
    });
    let mut state = test_state();
    state.capabilities = config.unwrap().capabilities();
    state.programs.set(vec!["bash"]).unwrap();
    let (_, capabilities) = get(&app(state), "/v1/capabilities").await;

    let names = |object: &serde_json::Value| {
        let fields = object.as_object().unwrap();
        fields.keys().cloned().collect::<Vec<_>>()
    };
    let documented = &document()["components"]["schemas"]["Capabilities"]["properties"];
    assert_eq!(names(&capabilities), names(documented));
    for part in ["commands", "exec", "files", "fetch"] {
        let documented = &documented[part]["properties"];
        assert_eq!(names(&capabilities[part]), names(documented), "{part}");
    }
}

#[tokio::test]
async fn openapi_lists_every_status_field() {
    let mut state = test_state();
    // These fields are optional.
    state.bash_health.latch_enforcement_failure("test");
    state.bash_sandbox.fallback_reason = Some("reason".into());
    state.bash_sandbox.landlock_error = Some("error".into());
    state.bash_sandbox.loopback_error = Some("error".into());
    let response = app(state).oneshot(get_request("/v1/status")).await.unwrap();
    let status: BTreeMap<String, serde_json::Value> =
        serde_json::from_value(error_body(response).await).unwrap();
    let documented: BTreeMap<String, serde_json::Value> =
        serde_json::from_value(document()["components"]["schemas"]["Status"]["properties"].clone())
            .unwrap();
    assert_eq!(
        status.keys().collect::<Vec<_>>(),
        documented.keys().collect::<Vec<_>>()
    );
}
