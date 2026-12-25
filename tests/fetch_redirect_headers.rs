//! Which headers of a command reach which site.

#[path = "support/broker.rs"]
mod broker;

use agent_runtime::fetch_broker::{BrokerConfig, UpstreamResponse};
use broker::{Broker, config, request, response};

const URL: &str = "https://public.example/";
const HEADERS: [(&str, &str); 7] = [
    ("PRIVATE-TOKEN", "secret"),
    ("X-Goog-Api-Key", "secret"),
    ("X-Demo", "value"),
    ("X-Demo", "another value"),
    ("Accept", "text/plain"),
    ("Range", "bytes=0-9"),
    ("User-Agent", "caller"),
];

/// Follows a redirect to `location` and returns the header names of the second request.
async fn redirected(config: BrokerConfig, location: &str) -> (Broker, Vec<String>) {
    let redirect = response(302, &[("location", location.as_bytes())], b"");
    let broker = Broker::new(config, [redirect, done()]);
    let mut head = request("GET", URL);
    head.headers = HEADERS
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .to_vec();
    broker.fetch(head).await.unwrap();
    let requests = broker.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let second = &requests[1].headers;
    let mut names = second
        .iter()
        .map(|(name, _)| name.to_string())
        .collect::<Vec<_>>();
    names.sort();
    drop(requests);
    (broker, names)
}

fn done() -> UpstreamResponse {
    response(200, &[], b"done")
}

#[tokio::test]
async fn another_origin_gets_only_harmless_headers() {
    let (broker, names) = redirected(config(&[]), "https://other.example/").await;
    assert_eq!(names, ["accept", "range", "user-agent"]);
    let audit = broker.audit.lock().unwrap();
    let sensitive = audit[0]["sensitive_headers"].as_array().unwrap();
    let names = sensitive
        .iter()
        .map(|header| header["name"].as_str().unwrap());
    assert_eq!(
        names.collect::<Vec<_>>(),
        ["private-token", "x-goog-api-key"]
    );
}

#[tokio::test]
async fn the_operator_can_let_more_headers_follow() {
    let kept = config(&[("AGENT_FETCH_REDIRECT_KEEP_HEADERS", "X-Demo, X-Other")]);
    let (_, names) = redirected(kept, "https://other.example/").await;
    assert_eq!(names, ["accept", "range", "user-agent", "x-demo", "x-demo"]);
}

#[tokio::test]
async fn the_same_origin_gets_all_headers_again() {
    let (_, names) = redirected(config(&[]), "/next").await;
    assert_eq!(names.len(), HEADERS.len());
}

#[tokio::test]
async fn sites_see_the_real_name_unless_configured() {
    let version = env!("CARGO_PKG_VERSION");
    let default = format!("agent-runtime/{version} (+https://github.com/CSUSTers/agent-runtime)");
    for (config, expected) in [
        (config(&[]), default.as_str()),
        (config(&[("AGENT_FETCH_USER_AGENT", "demo/1")]), "demo/1"),
    ] {
        let broker = Broker::new(config, [done()]);
        broker.fetch(request("GET", URL)).await.unwrap();
        let requests = broker.requests.lock().unwrap();
        assert_eq!(requests[0].headers["user-agent"], expected);
    }
}

#[test]
fn credential_headers_must_not_follow_a_redirect() {
    for (credentials, kept) in [("", "Accept-Encoding,Cookie"), ("X-Demo", "x-demo")] {
        let environment = |name: &str| {
            let value = match name {
                "AGENT_FETCH_SOCKET" | "AGENT_FETCH_HMAC_KEY_FILE" | "AGENT_FETCH_AUDIT_PATH" => {
                    "/unused"
                }
                "AGENT_FETCH_PEER_UID" | "AGENT_FETCH_PEER_GID" => "1",
                "AGENT_FETCH_DNS_SERVERS" => "192.0.2.53:53",
                "AGENT_FETCH_POLICY_VERSION" => "policy-v1",
                "AGENT_FETCH_CREDENTIAL_HEADERS" => credentials,
                "AGENT_FETCH_REDIRECT_KEEP_HEADERS" => kept,
                _ => return None,
            };
            Some(value.to_string())
        };
        let error = BrokerConfig::from_env(environment).unwrap_err().to_string();
        assert!(
            error.contains("AGENT_FETCH_REDIRECT_KEEP_HEADERS"),
            "{error}"
        );
    }
}
