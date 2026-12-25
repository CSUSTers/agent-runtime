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
        crate::http::protected_routes(),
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

#[test]
fn openapi_marks_the_public_endpoints_and_those_for_admins() {
    let names = |routes: Vec<crate::http::Route>| {
        routes.into_iter().map(|(path, _)| path).collect::<Vec<_>>()
    };
    let public = names(crate::http::public_routes());
    let admin = names(crate::http::admin_routes());
    for (path, operations) in paths(&document()) {
        for operation in operations.values() {
            let security = if public.contains(&path.as_str()) {
                Some(json!([]))
            } else if admin.contains(&path.as_str()) {
                Some(json!([{"adminToken": []}]))
            } else {
                None
            };
            assert_eq!(operation.get("security"), security.as_ref(), "{path}");
            assert_eq!(
                operation["responses"].get("401").is_none(),
                public.contains(&path.as_str()),
                "{path}"
            );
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
