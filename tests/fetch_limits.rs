//! The limits that an operator can raise, on both sides.
#![cfg(unix)]

use agent_runtime::{
    config::{FetchClaimLimits, RuntimeConfig, RuntimeFetchConfig},
    fetch_broker::BrokerConfig,
};
use std::time::Duration;

const MIB: u64 = 1024 * 1024;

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

/// The value itself is accepted, and the message for the next one names the maximum.
fn assert_maximum<T>(parse: impl Fn(&[(&str, &str)]) -> Result<T, String>, maxima: &[(&str, u64)]) {
    for (name, maximum) in maxima {
        assert!(
            parse(&[(name, &maximum.to_string())]).is_ok(),
            "{name}={maximum}"
        );
        let too_large = (maximum + 1).to_string();
        let Err(error) = parse(&[(name, &too_large)]) else {
            panic!("{name}={too_large} is accepted");
        };
        assert_eq!(error, format!("{name} must be between 1 and {maximum}"));
    }
}

#[test]
fn both_sides_share_defaults_and_maxima() {
    let runtime_limits = runtime(&[]).unwrap();
    let broker_config = broker(&[]).unwrap();
    assert_eq!(runtime_limits.max_concurrency, 2);
    assert_eq!(runtime_limits.max_requests, 20);
    assert_eq!(runtime_limits.max_request_bytes, 8 * MIB);
    assert_eq!(runtime_limits.max_response_bytes, 32 * MIB);
    assert_eq!(broker_config.max_concurrency, 2);
    assert_eq!(broker_config.max_requests, 20);
    assert_eq!(broker_config.request_body_max_bytes, 8 * MIB);
    assert_eq!(broker_config.response_decoded_max_bytes, 32 * MIB);

    assert_maximum(
        runtime,
        &[
            ("AGENT_RUNTIME_FETCH_MAX_CONCURRENCY", 16),
            ("AGENT_RUNTIME_FETCH_MAX_REQUESTS", 1000),
            ("AGENT_RUNTIME_FETCH_MAX_REQUEST_BYTES", 256 * MIB),
            ("AGENT_RUNTIME_FETCH_MAX_RESPONSE_BYTES", 1024 * MIB),
        ],
    );
    assert_maximum(
        broker,
        &[
            ("AGENT_FETCH_MAX_CONCURRENCY", 16),
            ("AGENT_FETCH_MAX_REQUESTS", 1000),
            ("AGENT_FETCH_REQUEST_BODY_MAX_BYTES", 256 * MIB),
            ("AGENT_FETCH_RESPONSE_DECODED_MAX_BYTES", 1024 * MIB),
        ],
    );
}

#[test]
fn the_other_limits_of_the_broker_can_be_raised_too() {
    let config = broker(&[]).unwrap();
    assert_eq!(config.response_network_max_bytes, 16 * MIB);
    assert_eq!(config.dns_timeout, Duration::from_secs(2));
    assert_eq!(config.connect_timeout, Duration::from_secs(3));
    assert_eq!(config.first_byte_timeout, Duration::from_secs(5));
    assert_eq!(config.total_timeout, Duration::from_secs(30));
    assert_eq!(config.handshake_timeout, Duration::from_secs(2));
    assert_eq!(config.pre_auth_connections, 64);
    assert_eq!(config.max_redirects, 5);

    assert_maximum(
        broker,
        &[
            ("AGENT_FETCH_RESPONSE_NETWORK_MAX_BYTES", 1024 * MIB),
            ("AGENT_FETCH_DNS_TIMEOUT_MS", 10_000),
            ("AGENT_FETCH_CONNECT_TIMEOUT_MS", 30_000),
            ("AGENT_FETCH_FIRST_BYTE_TIMEOUT_MS", 300_000),
            ("AGENT_FETCH_TOTAL_TIMEOUT_MS", 3_600_000),
            ("AGENT_FETCH_HANDSHAKE_TIMEOUT_MS", 30_000),
            ("AGENT_FETCH_PRE_AUTH_CONNECTIONS", 1024),
            ("AGENT_FETCH_MAX_REDIRECTS", 20),
        ],
    );
}
