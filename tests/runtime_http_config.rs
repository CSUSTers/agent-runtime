use agent_runtime::config::RuntimeConfig;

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
fn json_body_limit_has_a_default_and_a_range() {
    let name = "AGENT_RUNTIME_MAX_JSON_BODY_BYTES";
    assert_eq!(parse("", "").unwrap().max_json_body_bytes, 2_097_152);
    assert_eq!(parse(name, "1000").unwrap().max_json_body_bytes, 1000);
    for invalid in ["0", "", "x", "67108865"] {
        assert!(parse(name, invalid).unwrap_err().contains(name));
    }
}

#[test]
fn trace_can_be_limited_or_disabled() {
    let config = parse("", "").unwrap();
    assert_eq!(
        config.trace_jsonl_path.unwrap().to_str(),
        Some("logs/runtime-traces.jsonl")
    );
    assert_eq!(config.trace_max_bytes, 50 * 1024 * 1024);
    assert_eq!(config.trace_max_files, 5);
    assert_eq!(
        parse("AGENT_RUNTIME_TRACE_JSONL", "")
            .unwrap()
            .trace_jsonl_path,
        None
    );
    assert_eq!(
        parse("AGENT_RUNTIME_TRACE_MAX_BYTES", "0")
            .unwrap()
            .trace_max_bytes,
        0
    );
    for invalid in ["0", "101"] {
        assert!(parse("AGENT_RUNTIME_TRACE_MAX_FILES", invalid).is_err());
    }
}
