//! Headers with credentials that the broker adds and the command never sees.
#![cfg(unix)]

#[path = "support/broker.rs"]
mod broker;

use agent_runtime::fetch_broker::{BrokerConfig, ConfigError};
use broker::{Broker, request, response};
use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

const SECRET: &str = "Bearer very-secret-value";
const POLICIES: &str = r#"{"policies": {"api": {
    "allow_hosts": ["api.example", "api.example:8443", "other.example"],
    "credentials": [
        {"host": "API.example", "header": "Authorization", "value_file": "FILE"}
    ]
}}}"#;

fn load(policies: &str, secret: &str, mode: u32) -> Result<BrokerConfig, ConfigError> {
    let directory = tempfile::tempdir().unwrap();
    let value = directory.path().join("value");
    std::fs::write(&value, secret).unwrap();
    std::fs::set_permissions(&value, Permissions::from_mode(mode)).unwrap();
    let path = directory.path().join("policies.json");
    std::fs::write(&path, policies.replace("FILE", value.to_str().unwrap())).unwrap();
    broker::try_config(&[("AGENT_FETCH_POLICY_FILE", path.to_str().unwrap())])
}

fn api() -> BrokerConfig {
    load(POLICIES, &format!("{SECRET}\r\n"), 0o400).unwrap()
}

#[tokio::test]
async fn only_the_configured_host_gets_the_credential_and_only_over_https() {
    for (method, url, added) in [
        ("GET", "https://api.example/user", true),
        ("GET", "https://api.example./user", true),
        ("GET", "http://api.example/user", false),
        ("GET", "http://api.example:443/user", false),
        ("GET", "https://api.example:8443/user", false),
        ("GET", "https://other.example/user", false),
        ("TRACE", "https://api.example/user", false),
        ("trace", "https://api.example/user", false),
    ] {
        let broker = Broker::new(api(), [response(200, &[], b"")]).with_policy("api");
        let mut head = request(method, url);
        head.headers = vec![("authorization".to_string(), "of the command".to_string())];
        broker.fetch(head).await.unwrap();
        let requests = broker.requests.lock().unwrap();
        let expected = if added { SECRET } else { "of the command" };
        let headers = &requests[0].headers;
        assert_eq!(headers.get_all("authorization").iter().count(), 1);
        assert_eq!(headers["authorization"], expected, "{method} {url}");

        let audit = format!("{:?}", broker.audit.lock().unwrap());
        assert_eq!(
            audit.contains("added_headers\": Array [String(\"authorization"),
            added
        );
        assert!(!audit.contains("very-secret"), "{audit}");
    }
}

#[tokio::test]
async fn a_redirect_does_not_take_the_credential_along() {
    let redirect = response(302, &[("location", b"https://other.example/")], b"");
    let broker = Broker::new(api(), [redirect, response(200, &[], b"")]).with_policy("api");
    let head = request("GET", "https://api.example/");
    broker.fetch(head).await.unwrap();
    let requests = broker.requests.lock().unwrap();
    assert!(requests[0].headers.contains_key("authorization"));
    assert!(!requests[1].headers.contains_key("authorization"));
}

#[tokio::test]
async fn the_command_gets_no_session_instead() {
    let cookie: (&str, &[u8]) = ("set-cookie", b"session=logged-in");
    let answer = response(200, &[cookie, ("x-other", b"kept")], b"");
    let broker = Broker::new(api(), [answer]).with_policy("api");
    let head = request("GET", "https://api.example/");
    let (head, _) = broker.fetch(head).await.unwrap();
    assert_eq!(head.headers, [("x-other".to_string(), "kept".to_string())]);
}

#[test]
fn a_mistake_stops_the_broker_without_showing_the_value() {
    for (policies, secret, mode, reason) in [
        (POLICIES, SECRET, 0o444, "0400"),
        (POLICIES, "", 0o400, "not a header value"),
        (
            POLICIES,
            "very-secret\nsecond line",
            0o400,
            "not a header value",
        ),
        (
            &POLICIES.replace("Authorization", "Host"),
            SECRET,
            0o400,
            "Host",
        ),
        (
            &POLICIES.replace("API.example", "*.example"),
            SECRET,
            0o400,
            "*.example",
        ),
        (
            &POLICIES.replace("API.example", "third.example"),
            SECRET,
            0o400,
            "allow_hosts does not contain",
        ),
    ] {
        let error = load(policies, secret, mode).unwrap_err().to_string();
        assert!(error.contains(reason), "{reason}: {error}");
        assert!(!error.contains("very-secret"), "{error}");
    }
    let without_list = r#"{"policies": {"api": {"credentials": [
        {"host": "api.example", "header": "Authorization", "value_file": "FILE"}
    ]}}}"#;
    let error = load(without_list, SECRET, 0o400).unwrap_err().to_string();
    assert!(error.contains("needs allow_hosts"), "{error}");
}

#[test]
fn the_configuration_does_not_print_the_value() {
    assert!(!format!("{:?}", api()).contains("very-secret"));
}
