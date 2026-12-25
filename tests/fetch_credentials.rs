//! Headers with credentials that the broker adds and the command never sees.
#![cfg(unix)]

#[path = "support/broker.rs"]
mod broker;
#[cfg(target_os = "linux")]
#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::{
    fetch_broker::{BrokerConfig, ConfigError, UpstreamResponse},
    fetch_protocol::{ErrorCode, FetchCredentials, SecretString},
};
use broker::{Broker, request, response};
use std::{fs::Permissions, os::unix::fs::PermissionsExt as _};

const SECRET: &str = "Bearer very-secret-value";
const POLICIES: &str = r#"{"policies": {"api": {
    "allow_hosts": ["api.example", "api.example:8443", "other.example"],
    "credentials": [
        {"host": "API.example", "header": "Authorization", "value_file": "FILE"}
    ]
}}}"#;
const FROM_FILE: &str = r#""value_file": "FILE""#;
const FROM_REQUEST: &str = r#""from_request": "api-user""#;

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

fn api_from_request() -> BrokerConfig {
    load(&POLICIES.replace(FROM_FILE, FROM_REQUEST), "", 0o400).unwrap()
}

fn sent(credentials: &[(&str, &str)]) -> FetchCredentials {
    credentials
        .iter()
        .map(|(name, value)| (name.to_string(), SecretString::new(*value)))
        .collect()
}

/// The same credential, once from the file and once from the request for the command.
fn brokers(answers: impl Fn() -> Vec<UpstreamResponse>) -> [Broker; 2] {
    let credentials = sent(&[("api-user", SECRET), ("unused", "very-secret-too")]);
    [
        Broker::new(api(), answers()).with_policy("api"),
        Broker::new(api_from_request(), answers())
            .with_policy("api")
            .with_credentials(credentials),
    ]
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
        for broker in brokers(|| vec![response(200, &[], b"")]) {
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
}

#[tokio::test]
async fn every_request_after_a_redirect_is_judged_anew() {
    let redirect = |to: &str| response(302, &[("location", to.as_bytes())], b"");
    for broker in brokers(|| {
        vec![
            redirect("https://other.example/"),
            redirect("https://api.example/"),
            response(200, &[], b""),
        ]
    }) {
        let head = request("GET", "https://api.example/");
        broker.fetch(head).await.unwrap();
        let requests = broker.requests.lock().unwrap();
        let added = requests
            .iter()
            .map(|request| request.headers.contains_key("authorization"));
        assert_eq!(added.collect::<Vec<_>>(), [true, false, true]);
    }
}

#[tokio::test]
async fn the_command_gets_no_session_instead() {
    let cookie: (&str, &[u8]) = ("set-cookie", b"session=logged-in");
    for broker in brokers(|| vec![response(200, &[cookie, ("x-other", b"kept")], b"")]) {
        let head = request("GET", "https://api.example/");
        let (head, _) = broker.fetch(head).await.unwrap();
        assert_eq!(head.headers, [("x-other".to_string(), "kept".to_string())]);
    }
}

#[tokio::test]
async fn a_request_whose_value_is_missing_is_refused_and_not_sent_without_it() {
    let redirect = || response(302, &[("location", b"https://api.example/")], b"");
    for (url, requests) in [("https://api.example/", 0), ("https://other.example/", 1)] {
        let broker = Broker::new(api_from_request(), [redirect(), response(200, &[], b"")])
            .with_policy("api")
            .with_credentials(sent(&[("another", SECRET)]));
        let result = broker.fetch(request("GET", url)).await;
        assert_eq!(result.unwrap_err(), ErrorCode::Policy);
        assert_eq!(broker.requests.lock().unwrap().len(), requests, "{url}");
        let audit = broker.audit.lock().unwrap();
        assert_eq!(audit[1]["final_origin"], "https://api.example");
        assert_eq!(audit[1]["rejection_reason"], "policy");
        let detail = audit[1]["rejection_detail"].as_str().unwrap();
        assert!(detail.contains("credential api-user"), "{detail}");
        assert!(!format!("{audit:?}").contains("very-secret"), "{audit:?}");
    }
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
        (
            &POLICIES.replace(FROM_FILE, &format!("{FROM_FILE}, {FROM_REQUEST}")),
            SECRET,
            0o400,
            "one of value_file and from_request",
        ),
        (
            &POLICIES.replace(&format!(", {FROM_FILE}"), ""),
            SECRET,
            0o400,
            "one of value_file and from_request",
        ),
        (
            &POLICIES.replace(FROM_FILE, r#""from_request": "Bearer very-secret""#),
            SECRET,
            0o400,
            "from_request must consist of",
        ),
    ] {
        let error = load(policies, secret, mode).unwrap_err().to_string();
        assert!(error.contains(reason), "{reason}: {error}");
        assert!(!error.contains("very-secret"), "{error}");
    }
    for value in [FROM_FILE, FROM_REQUEST] {
        let without_list = r#"{"policies": {"api": {"credentials": [
            {"host": "api.example", "header": "Authorization", VALUE}
        ]}}}"#;
        let without_list = without_list.replace("VALUE", value);
        let error = load(&without_list, SECRET, 0o400).unwrap_err().to_string();
        assert!(error.contains("needs allow_hosts"), "{error}");
    }
}

#[test]
fn the_configuration_does_not_print_the_value() {
    assert!(!format!("{:?}", api()).contains("very-secret"));
}

#[cfg(target_os = "linux")]
mod command {
    use super::{
        Broker, FetchCredentials, SECRET, api_from_request, proxy::Command, response, sent,
    };

    /// Returns the broker, the exit code and everything that the command sees.
    async fn fetch(credentials: FetchCredentials) -> (Broker, Option<i32>, String) {
        let command = Command::with_credentials("api", credentials);
        let broker = Broker::new(api_from_request(), [response(200, &[], b"")]);
        let args = ["--headers", "https://api.example/"];
        let child = command.fetch(&args).spawn().unwrap();
        let session = broker.serve(command.broker.accept().await.unwrap().0);
        let output = child.wait_with_output().await.unwrap();
        session.await.unwrap();
        command.launch.lifecycle.revoke_and_wait().await.unwrap();
        let visible = format!("{:?} {output:?}", command.launch.environment);
        (broker, output.status.code(), visible)
    }

    #[tokio::test]
    async fn a_value_reaches_the_site_and_not_the_command() {
        // The longest one that a request may contain. In the protocol it is twice as long.
        let longest = "\"".repeat(8 * 1024 - "api-user".len() - SECRET.len() - "unused".len());
        let credentials = sent(&[("api-user", SECRET), ("unused", &longest)]);
        let (broker, exit, visible) = fetch(credentials).await;
        assert_eq!(exit, Some(0), "{visible}");
        let requests = broker.requests.lock().unwrap();
        assert_eq!(requests[0].headers["authorization"], SECRET);
        assert!(!visible.contains("very-secret"), "{visible}");
    }

    #[tokio::test]
    async fn the_command_learns_which_value_is_missing() {
        let (broker, exit, visible) = fetch(sent(&[])).await;
        assert_eq!(exit, Some(65), "{visible}");
        assert!(visible.contains("credential api-user"), "{visible}");
        assert!(broker.requests.lock().unwrap().is_empty());
    }
}
