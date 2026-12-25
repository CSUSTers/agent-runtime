//! The policies in the file of the broker, and the choice of one for a command.

#[path = "support/broker.rs"]
mod broker;
#[cfg(target_os = "linux")]
#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::{
    fetch_broker::{BrokerConfig, ConfigError},
    fetch_protocol::ErrorCode,
};
use broker::{Broker, config, request, response};

fn load(policies: &str) -> Result<BrokerConfig, ConfigError> {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("policies.json");
    std::fs::write(&path, policies).unwrap();
    broker::try_config(&[("AGENT_FETCH_POLICY_FILE", path.to_str().unwrap())])
}

const POLICIES: &str = r#"{"policies": {
    "github": {
        "allow_hosts": [
            "github.example", "*.Content.example.", "b\u00fccher.example",
            "8.8.4.4", "[2001:4860:4860::8888]", "ports.example:8443",
            "10-0-0-1.private.example"
        ]
    },
    "nothing": {"allow_hosts": []},
    "everything": {}
}}"#;

#[tokio::test]
async fn only_listed_hosts_are_reachable_and_the_others_are_not_even_resolved() {
    for (url, allowed) in [
        ("https://github.example/", true),
        ("http://GitHub.example./", true),
        ("https://www.github.example/", false),
        ("https://a.content.example/", true),
        ("https://a.b.content.example/", true),
        ("https://content.example/", false),
        ("https://badcontent.example/", false),
        ("https://content.example.other.example/", false),
        ("https://xn--bcher-kva.example/", true),
        ("https://8.8.4.4/", true),
        ("https://8.8.8.8/", false),
        ("https://[2001:4860:4860:0::8888]/", true),
        ("https://github.example:8443/", false),
        ("https://ports.example:8443/", true),
        ("https://ports.example/", false),
    ] {
        let answer = response(200, &[], b"");
        let broker = Broker::new(load(POLICIES).unwrap(), [answer]).with_policy("github");
        let result = broker.fetch(request("GET", url)).await;
        assert_eq!(result.is_ok(), allowed, "{url}: {result:?}");
        let audit = broker.audit.lock().unwrap();
        assert_eq!(audit[1]["policy"], "github");
        if !allowed {
            assert_eq!(result.unwrap_err(), ErrorCode::Policy);
            assert_eq!(broker.broker.metrics().resolver_calls, 0, "{url}");
            assert_eq!(audit[1]["rejection_reason"], "policy");
        }
    }
}

#[tokio::test]
async fn a_listed_host_is_no_way_around_the_other_checks() {
    // The name is on the list and resolves to a private address.
    let broker = Broker::new(load(POLICIES).unwrap(), []).with_policy("github");
    let result = broker
        .fetch(request("GET", "https://10-0-0-1.private.example/"))
        .await;
    assert_eq!(result.unwrap_err(), ErrorCode::Policy);

    let redirect = response(302, &[("location", b"https://other.example/")], b"");
    let broker = Broker::new(load(POLICIES).unwrap(), [redirect]).with_policy("github");
    let result = broker
        .fetch(request("GET", "https://github.example/"))
        .await;
    assert_eq!(result.unwrap_err(), ErrorCode::Policy);
    assert_eq!(broker.requests.lock().unwrap().len(), 1);
    let audit = broker.audit.lock().unwrap();
    assert_eq!(audit[1]["final_origin"], "https://other.example");
}

#[tokio::test]
async fn unknown_policies_are_rejected_and_public_is_no_fallback() {
    let url = "https://public.example/";
    // Without a file there is only `public`. The file above does not define it.
    for (config, policy) in [
        (config(&[]), Some("github")),
        (load(POLICIES).unwrap(), None),
    ] {
        let mut broker = Broker::new(config, [response(200, &[], b"")]);
        if let Some(policy) = policy {
            broker = broker.with_policy(policy);
        }
        let result = broker.fetch(request("GET", url)).await;
        assert_eq!(result.unwrap_err(), ErrorCode::Policy);
        assert!(broker.requests.lock().unwrap().is_empty());
        let audit = broker.audit.lock().unwrap();
        let detail = audit[1]["rejection_detail"].as_str().unwrap();
        assert!(detail.contains("not defined"), "{detail}");
    }
    let broker = Broker::new(load(POLICIES).unwrap(), [response(200, &[], b"")]);
    let broker = broker.with_policy("everything");
    broker.fetch(request("GET", url)).await.unwrap();
}

#[test]
fn a_file_with_an_error_stops_the_broker() {
    for (policies, reason) in [
        ("", "EOF"),
        (r#"{"policies": {"a": {"allow_host": []}}}"#, "allow_host"),
        (r#"{"policies": {}, "peers": []}"#, "peers"),
        (r#"{"policies": {"a": {}, "a": {}}}"#, "defined twice"),
        (r#"{"policies": {"none": {}}}"#, "reserved"),
        (r#"{"policies": {"a b": {}}}"#, "a b"),
        (r#"{"policies": {"a": {"allow_hosts": null}}}"#, "null"),
        (r#"{"policies": {"a": {"allow_hosts": ["*"]}}}"#, "\"*\""),
        (
            r#"{"policies": {"a": {"allow_hosts": ["a.*.example"]}}}"#,
            "a.*",
        ),
        (
            r#"{"policies": {"a": {"allow_hosts": ["https://a.example"]}}}"#,
            "https://",
        ),
        (
            r#"{"policies": {"a": {"allow_hosts": ["a.example/x"]}}}"#,
            "a.example/x",
        ),
        (
            r#"{"policies": {"a": {"allow_hosts": ["a.example:0"]}}}"#,
            "a.example:0",
        ),
        (
            r#"{"policies": {"a": {"allow_hosts": ["*.10.0.0.1"]}}}"#,
            "10.0.0.1",
        ),
        (r#"{"policies": {"a": {"allow_hosts": [""]}}}"#, "\"\""),
    ] {
        let error = load(policies).expect_err(policies).to_string();
        assert!(error.contains("policies.json"), "{error}");
        assert!(error.contains(reason), "{reason}: {error}");
    }
    for (path, reason) in [
        ("/missing/policies.json", "/missing/policies.json"),
        ("", "AGENT_FETCH_POLICY_FILE"),
    ] {
        let error = broker::try_config(&[("AGENT_FETCH_POLICY_FILE", path)]);
        let error = error.unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
    }
}

#[cfg(target_os = "linux")]
mod command {
    use super::{Broker, load, proxy::Command, response};
    use futures_util::FutureExt as _;

    const URL: &str = "https://public.example/";

    #[tokio::test]
    async fn the_policy_none_never_reaches_the_broker() {
        let command = Command::with_policy("none");
        let output = command.fetch(&[URL]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(69));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("fetch policy of this command is none"),
            "{stderr}"
        );
        assert!(command.broker.accept().now_or_never().is_none());
        command.launch.lifecycle.revoke_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn the_policy_of_a_command_reaches_the_broker() {
        for (policy, exit) in [("everything", 0), ("nothing", 65)] {
            let command = Command::with_policy(policy);
            let broker = Broker::new(load(super::POLICIES).unwrap(), [response(200, &[], b"")]);
            let child = command.fetch(&[URL]).spawn().unwrap();
            let session = broker.serve(command.broker.accept().await.unwrap().0);
            let output = child.wait_with_output().await.unwrap();
            session.await.unwrap();
            assert_eq!(output.status.code(), Some(exit), "{policy}: {output:?}");
            command.launch.lifecycle.revoke_and_wait().await.unwrap();
        }
    }
}
