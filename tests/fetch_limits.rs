//! The limits that an operator can change, on both sides. tests/configuration_docs.rs tests their
//! defaults and ranges.
#![cfg(unix)]

use agent_runtime::{
    config::{FetchClaimLimits, RuntimeConfig, RuntimeFetchConfig},
    fetch_broker::BrokerConfig,
};
use std::time::Duration;

fn broker(overrides: &[(&str, &str)]) -> Result<BrokerConfig, String> {
    let required = [
        ("AGENT_FETCH_SOCKET", "/unused.sock"),
        ("AGENT_FETCH_PEER_UID", "101"),
        ("AGENT_FETCH_PEER_GID", "102"),
        ("AGENT_FETCH_HMAC_KEY_FILE", "/unused.key"),
        ("AGENT_FETCH_DNS_SERVERS", "192.0.2.53:53"),
        ("AGENT_FETCH_AUDIT_PATH", "/unused.jsonl"),
        ("AGENT_FETCH_POLICY_VERSION", "policy-v1"),
    ];
    BrokerConfig::from_env(|name| lookup(&[overrides, &required].concat(), name))
        .map_err(|error| error.to_string())
}

fn runtime(overrides: &[(&str, &str)]) -> Result<FetchClaimLimits, String> {
    let required = [
        ("AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT", "/aggregate"),
        ("AGENT_RUNTIME_CGROUP_ROOT", "/cgroup"),
        ("AGENT_RUNTIME_WORKSPACE_MAX_BYTES", "1048576"),
        ("AGENT_RUNTIME_TOKEN", "secret"),
        ("AGENT_RUNTIME_FETCH_ENABLED", "true"),
        ("AGENT_FETCH_SOCKET", "/unused.sock"),
        ("AGENT_FETCH_HMAC_KEY_FILE", "/unused.key"),
        ("AGENT_FETCH_POLICY_VERSION", "policy-v1"),
    ];
    let config = RuntimeConfig::from_env(|name| lookup(&[overrides, &required].concat(), name))
        .map_err(|error| error.to_string())?;
    match config.fetch {
        RuntimeFetchConfig::Enabled { limits, .. } => Ok(limits),
        RuntimeFetchConfig::Disabled => panic!("fetch is enabled"),
    }
}

fn lookup(values: &[(&str, &str)], name: &str) -> Option<String> {
    values
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}

#[test]
fn every_limit_of_the_runtime_can_be_changed() {
    let limits = runtime(&[
        ("AGENT_RUNTIME_FETCH_MAX_CONCURRENCY", "3"),
        ("AGENT_RUNTIME_FETCH_MAX_REQUESTS", "4"),
        ("AGENT_RUNTIME_FETCH_MAX_REQUEST_BYTES", "5"),
        ("AGENT_RUNTIME_FETCH_MAX_RESPONSE_BYTES", "6"),
    ])
    .unwrap();
    assert_eq!(limits.max_concurrency, 3);
    assert_eq!(limits.max_requests, 4);
    assert_eq!(limits.max_request_bytes, 5);
    assert_eq!(limits.max_response_bytes, 6);
}

#[test]
fn every_limit_of_the_broker_can_be_changed() {
    let config = broker(&[
        ("AGENT_FETCH_MAX_CONCURRENCY", "3"),
        ("AGENT_FETCH_MAX_REQUESTS", "4"),
        ("AGENT_FETCH_REQUEST_BODY_MAX_BYTES", "5"),
        ("AGENT_FETCH_RESPONSE_DECODED_MAX_BYTES", "6"),
        ("AGENT_FETCH_RESPONSE_NETWORK_MAX_BYTES", "7"),
        ("AGENT_FETCH_DNS_TIMEOUT_MS", "8"),
        ("AGENT_FETCH_CONNECT_TIMEOUT_MS", "9"),
        ("AGENT_FETCH_FIRST_BYTE_TIMEOUT_MS", "10"),
        ("AGENT_FETCH_TOTAL_TIMEOUT_MS", "11"),
        ("AGENT_FETCH_HANDSHAKE_TIMEOUT_MS", "12"),
        ("AGENT_FETCH_PRE_AUTH_CONNECTIONS", "13"),
        ("AGENT_FETCH_MAX_REDIRECTS", "14"),
    ])
    .unwrap();
    assert_eq!(config.max_concurrency, 3);
    assert_eq!(config.max_requests, 4);
    assert_eq!(config.request_body_max_bytes, 5);
    assert_eq!(config.response_decoded_max_bytes, 6);
    assert_eq!(config.response_network_max_bytes, 7);
    assert_eq!(config.dns_timeout, Duration::from_millis(8));
    assert_eq!(config.connect_timeout, Duration::from_millis(9));
    assert_eq!(config.first_byte_timeout, Duration::from_millis(10));
    assert_eq!(config.total_timeout, Duration::from_millis(11));
    assert_eq!(config.handshake_timeout, Duration::from_millis(12));
    assert_eq!(config.pre_auth_connections, 13);
    assert_eq!(config.max_redirects, 14);
}
