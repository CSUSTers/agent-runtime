use agent_runtime::config::RuntimeConfig;
use std::time::Duration;

fn parse(name: &str, value: &str) -> Result<RuntimeConfig, String> {
    RuntimeConfig::from_env(|key| match key {
        _ if key == name => Some(value.to_string()),
        "AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT" => Some("/cgroup".to_string()),
        "AGENT_RUNTIME_CGROUP_ROOT" => Some("/cgroup/commands".to_string()),
        "AGENT_RUNTIME_WORKSPACE_MAX_BYTES" => Some("1000".to_string()),
        "AGENT_RUNTIME_TOKEN" => Some("token".to_string()),
        _ => None,
    })
    .map_err(|error| error.to_string())
}

#[test]
fn file_limits_have_defaults_and_ranges() {
    let config = parse("", "").unwrap();
    assert_eq!(config.namespace_max_bytes, config.workspace_max_bytes);
    assert_eq!(config.read_bytes_max_bytes, 268_435_456);
    assert_eq!(config.transfer_idle_timeout, Duration::from_secs(60));
    assert_eq!(config.workspace_ttl, None);
    let ttl = parse("AGENT_RUNTIME_WORKSPACE_TTL_SECS", "600").unwrap();
    assert_eq!(ttl.workspace_ttl, Some(Duration::from_secs(600)));
    let ttl = parse("AGENT_RUNTIME_WORKSPACE_TTL_SECS", "0").unwrap();
    assert_eq!(ttl.workspace_ttl, None);

    let name = "AGENT_RUNTIME_NAMESPACE_MAX_BYTES";
    assert_eq!(parse(name, "400").unwrap().namespace_max_bytes, 400);
    for (name, invalid) in [
        (name, "0"),
        (name, "1001"),
        ("AGENT_RUNTIME_READ_BYTES_MAX_BYTES", "0"),
        ("AGENT_RUNTIME_TRANSFER_IDLE_TIMEOUT_SECS", "0"),
        ("AGENT_RUNTIME_TRANSFER_IDLE_TIMEOUT_SECS", "3601"),
        // Probably meant as minutes or days.
        ("AGENT_RUNTIME_WORKSPACE_TTL_SECS", "599"),
        ("AGENT_RUNTIME_WORKSPACE_TTL_SECS", ""),
        ("AGENT_RUNTIME_WORKSPACE_TTL_SECS", "315360001"),
    ] {
        assert!(parse(name, invalid).unwrap_err().contains(name));
    }
}

#[test]
fn admin_token_is_optional_and_not_the_normal_one() {
    let name = "AGENT_RUNTIME_ADMIN_TOKEN";
    for unset in ["", "  "] {
        assert!(parse(name, unset).unwrap().admin_token.is_none());
    }
    let config = parse(name, " admin-secret ").unwrap();
    assert!(!format!("{config:?}").contains("admin-secret"));
    let token = config.admin_token.unwrap();
    assert_eq!(token.expose_secret(), "admin-secret");
    assert!(parse(name, "token").unwrap_err().contains(name));
}
