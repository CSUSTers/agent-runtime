use agent_runtime::fetch_broker::BrokerConfig;

const REQUIRED: [(&str, &str); 7] = [
    ("AGENT_FETCH_SOCKET", "/run/fetch.sock"),
    ("AGENT_FETCH_PEER_UID", "101"),
    ("AGENT_FETCH_PEER_GID", "102"),
    ("AGENT_FETCH_HMAC_KEY_FILE", "/run/fetch.key"),
    ("AGENT_FETCH_DNS_SERVERS", "192.0.2.53:53"),
    ("AGENT_FETCH_AUDIT_PATH", "/run/audit.jsonl"),
    ("AGENT_FETCH_POLICY_VERSION", "policy-v1"),
];

fn parse(values: &[(&str, &str)]) -> Result<BrokerConfig, String> {
    BrokerConfig::from_env(|name| {
        values
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string())
    })
    .map_err(|error| error.to_string())
}

fn with(name: &'static str, value: &'static str) -> Result<BrokerConfig, String> {
    parse(&[&REQUIRED[..], &[(name, value)]].concat())
}

#[test]
fn all_missing_variables_are_named_at_once() {
    let error = parse(&[]).unwrap_err();
    for (name, _) in REQUIRED {
        assert!(error.contains(name), "{name}: {error}");
    }
    let mut blank = REQUIRED;
    blank[1].1 = " ";
    blank[5].1 = "";
    let error = parse(&blank).unwrap_err();
    assert!(error.contains(blank[1].0) && error.contains(blank[5].0));
    assert!(!error.contains(blank[0].0), "{error}");
}

#[test]
fn the_required_variables_are_enough() {
    let config = parse(&REQUIRED).unwrap();
    assert!(config.deny_cidrs.is_empty());
    assert!(
        with("AGENT_FETCH_DENY_CIDRS", " ")
            .unwrap()
            .deny_cidrs
            .is_empty()
    );
    let error = with("AGENT_FETCH_DENY_CIDRS", "10.0.0.0").unwrap_err();
    assert!(error.contains("AGENT_FETCH_DENY_CIDRS"));
}

#[test]
fn the_broker_can_still_be_turned_off() {
    assert!(with("AGENT_FETCH_ENABLED", "true").is_ok());
    let error = with("AGENT_FETCH_ENABLED", "false").unwrap_err();
    assert!(error.contains("does not start"), "{error}");
    assert!(with("AGENT_FETCH_ENABLED", "no").is_err());
}

#[test]
fn the_ratio_variable_of_older_deployments_is_ignored() {
    assert!(with("AGENT_FETCH_MAX_DECOMPRESSION_RATIO", "5").is_ok());
}
