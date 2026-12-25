use agent_runtime::{
    config::{ConfiguredSandboxMode, LandlockPolicy, RuntimeConfig, RuntimeFetchConfig},
    fetch_broker::BrokerConfig,
    fetch_protocol::FETCH_PROTOCOL_VERSION,
};
use serde_json::json;
use std::{collections::HashMap, net::SocketAddr, path::PathBuf, time::Duration};

fn absolute(name: &str) -> String {
    std::env::temp_dir()
        .join("agent-runtime-config-tests")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

fn runtime_env() -> HashMap<&'static str, String> {
    HashMap::from([
        ("AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT", absolute("aggregate")),
        ("AGENT_RUNTIME_CGROUP_ROOT", absolute("cgroup")),
        (
            "AGENT_RUNTIME_WORKSPACE_MAX_BYTES",
            (512_u64 * 1024 * 1024).to_string(),
        ),
        ("AGENT_RUNTIME_TOKEN", "runtime-secret".to_string()),
    ])
}

fn parse_runtime(values: &HashMap<&str, String>) -> Result<RuntimeConfig, String> {
    RuntimeConfig::from_env(|name| values.get(name).cloned()).map_err(|error| error.to_string())
}

#[test]
fn runtime_config_has_exact_approved_defaults() {
    let config = parse_runtime(&runtime_env()).unwrap();

    assert_eq!(
        config.listen_addr,
        "0.0.0.0:8080".parse::<SocketAddr>().unwrap()
    );
    assert_eq!(config.workspace_root, PathBuf::from("workspaces"));
    assert_eq!(config.skills_root, Some(PathBuf::from("skills")));
    assert_eq!(config.workspace_max_bytes, 512 * 1024 * 1024);
    assert_eq!(config.command_limits.pids_max, 64);
    assert_eq!(config.command_limits.memory_max_bytes, 256 * 1024 * 1024);
    assert_eq!(config.command_limits.memory_swap_max_bytes, 0);
    assert_eq!(config.command_limits.cpu_quota_us, 100_000);
    assert_eq!(config.command_limits.cpu_period_us, 100_000);
    assert_eq!(config.command_limits.cpu_budget, Duration::from_secs(120));
    // Calculated from the parent cgroup, see tests/cgroup_parent.rs.
    assert_eq!(config.command_nproc, None);
    assert_eq!(config.max_concurrent_commands, None);
    assert_eq!(config.max_commands_per_namespace, None);
    assert_eq!(config.command_nofile, 256);
    assert_eq!(config.command_fsize_bytes, 64 * 1024 * 1024);
    assert_eq!(config.bash_sandbox, ConfiguredSandboxMode::Namespace);
    assert_eq!(config.bash_landlock, LandlockPolicy::Auto);
    assert_eq!(config.command_timeout, Duration::from_secs(120));
    assert_eq!(config.command_queue_timeout, Duration::from_secs(30));
    assert_eq!(config.bash_recovery_attempts, 6);
    assert!((1..=1024).contains(&config.max_connections));
    assert_eq!(config.header_timeout, Duration::from_secs(120));
    assert!(!config.allow_root);
    assert!(matches!(config.fetch, RuntimeFetchConfig::Disabled));
}

#[test]
fn capabilities_have_the_limits_and_leave_out_what_is_off() {
    let mut values = runtime_env();
    let mut capabilities = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "max_output_chars": 12_000,
        "commands": {
            "timeout_ms": 120_000,
            "queue_ms": 30_000,
            "memory_bytes": 268_435_456,
            "processes": 64,
        },
        "exec": {
            "timeout_ms": 3_600_000,
            "idle_timeout_ms": 600_000,
            "max_per_namespace": 2,
            "output_bytes": 1_048_576,
            "retention_ms": 300_000,
        },
        "files": {
            "max_json_body_bytes": 2_097_152,
            "max_read_bytes": 268_435_456,
            "max_write_bytes": 268_435_456,
        },
    });
    let parse = |values: &_| parse_runtime(values).unwrap().capabilities();
    assert_eq!(parse(&values), capabilities);

    values.extend([
        ("AGENT_RUNTIME_NAMESPACE_MAX_BYTES", "1000".to_string()),
        ("AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE", "2".to_string()),
        ("AGENT_RUNTIME_EXEC_IDLE_SECS", "0".to_string()),
        ("AGENT_RUNTIME_FETCH_ENABLED", "true".to_string()),
        ("AGENT_RUNTIME_FETCH_DEFAULT_POLICY", "github".to_string()),
        ("AGENT_FETCH_SOCKET", absolute("fetch.sock")),
        ("AGENT_FETCH_HMAC_KEY_FILE", absolute("hmac.key")),
        ("AGENT_FETCH_POLICY_VERSION", "1".to_string()),
    ]);
    capabilities["files"]["namespace_max_bytes"] = json!(1000);
    capabilities["commands"]["max_per_namespace"] = json!(2);
    capabilities["fetch"] = json!({"default_policy": "github"});
    let exec = capabilities["exec"].as_object_mut().unwrap();
    exec.remove("idle_timeout_ms").unwrap();
    assert_eq!(parse(&values), capabilities);

    values.extend([
        ("AGENT_RUNTIME_FETCH_ENABLED", "false".to_string()),
        ("AGENT_RUNTIME_BASH_ENABLED", "false".to_string()),
    ]);
    for part in ["fetch", "exec", "commands"] {
        capabilities.as_object_mut().unwrap().remove(part).unwrap();
    }
    assert_eq!(parse(&values), capabilities);
}

#[test]
fn sandbox_environment_overrides_file_before_policy_check() {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        file.path(),
        r#"{"bash_sandbox":"namespace","bash_landlock":"required"}"#,
    )
    .unwrap();
    let mut values = runtime_env();
    values.insert(
        "AGENT_RUNTIME_CONFIG_FILE",
        file.path().display().to_string(),
    );
    let config = parse_runtime(&values).unwrap();
    assert_eq!(config.bash_sandbox, ConfiguredSandboxMode::Namespace);
    assert_eq!(config.bash_landlock, LandlockPolicy::Required);
    values.insert("AGENT_RUNTIME_BASH_SANDBOX", "proot".into());
    assert!(parse_runtime(&values).is_err());
    values.insert("AGENT_RUNTIME_BASH_LANDLOCK", "off".into());
    let config = parse_runtime(&values).unwrap();
    assert_eq!(config.bash_sandbox, ConfiguredSandboxMode::Proot);
    assert_eq!(config.bash_landlock, LandlockPolicy::Off);
}

#[test]
fn invalid_sandbox_file_fails_even_with_environment_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runtime.json");
    let mut values = runtime_env();
    values.insert("AGENT_RUNTIME_BASH_SANDBOX", "auto".into());
    values.insert("AGENT_RUNTIME_BASH_LANDLOCK", "auto".into());
    for invalid in [dir.path(), &path] {
        values.insert("AGENT_RUNTIME_CONFIG_FILE", invalid.display().to_string());
        assert!(parse_runtime(&values).is_err());
    }
    for invalid in [
        "{",
        r#"{"unknown":1}"#,
        r#"{"bash_sandbox":""}"#,
        r#"{"bash_landlock":"bad"}"#,
    ] {
        std::fs::write(&path, invalid).unwrap();
        assert!(parse_runtime(&values).is_err(), "{invalid}");
    }
}

#[test]
fn runtime_config_requires_every_unbounded_security_input() {
    for name in [
        "AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT",
        "AGENT_RUNTIME_CGROUP_ROOT",
        "AGENT_RUNTIME_WORKSPACE_MAX_BYTES",
        "AGENT_RUNTIME_TOKEN",
    ] {
        let mut missing = runtime_env();
        missing.remove(name);
        let error = parse_runtime(&missing).unwrap_err();
        assert!(error.contains(name), "{name}: {error}");

        let mut blank = runtime_env();
        blank.insert(name, " \t ".to_string());
        let error = parse_runtime(&blank).unwrap_err();
        assert!(error.contains(name), "{name}: {error}");
    }
}

#[test]
fn runtime_config_accepts_explicitly_disabled_skills_root() {
    let mut values = runtime_env();
    values.insert("AGENT_RUNTIME_SKILLS_ROOT", " \t ".to_string());

    assert_eq!(parse_runtime(&values).unwrap().skills_root, None);
}

#[test]
fn disabled_fetch_does_not_read_broker_configuration() {
    let mut values = runtime_env();
    values.insert("AGENT_FETCH_SOCKET", "relative.sock".to_string());
    values.insert("AGENT_FETCH_HMAC_KEY_FILE", "relative.key".to_string());
    values.insert("AGENT_FETCH_POLICY_VERSION", "".to_string());

    assert!(matches!(
        parse_runtime(&values).unwrap().fetch,
        RuntimeFetchConfig::Disabled
    ));
}

#[test]
fn enabled_fetch_requires_and_bounds_private_broker_configuration() {
    let mut values = runtime_env();
    values.insert("AGENT_RUNTIME_FETCH_ENABLED", "true".to_string());
    values.insert("AGENT_FETCH_SOCKET", absolute("fetch.sock"));
    values.insert("AGENT_FETCH_HMAC_KEY_FILE", absolute("fetch.key"));
    values.insert("AGENT_FETCH_POLICY_VERSION", "policy-v1".to_string());
    let config = parse_runtime(&values).unwrap();
    let RuntimeFetchConfig::Enabled { limits, .. } = config.fetch else {
        panic!("fetch should be enabled");
    };
    assert_eq!(limits.protocol_version, FETCH_PROTOCOL_VERSION);
    assert_eq!(limits.max_concurrency, 2);
    assert_eq!(limits.max_requests, 20);

    values.remove("AGENT_FETCH_SOCKET");
    assert!(
        parse_runtime(&values)
            .unwrap_err()
            .contains("AGENT_FETCH_SOCKET")
    );
}

#[test]
fn runtime_config_rejects_zero_overflow_and_malformed_numbers() {
    for name in [
        "AGENT_RUNTIME_WORKSPACE_MAX_BYTES",
        "AGENT_RUNTIME_COMMAND_PIDS_MAX",
        "AGENT_RUNTIME_COMMAND_MEMORY_MAX_BYTES",
        "AGENT_RUNTIME_COMMAND_CPU_QUOTA_US",
        "AGENT_RUNTIME_COMMAND_CPU_PERIOD_US",
        "AGENT_RUNTIME_COMMAND_CPU_BUDGET_SECS",
        "AGENT_RUNTIME_COMMAND_NPROC",
        "AGENT_RUNTIME_COMMAND_NOFILE",
        "AGENT_RUNTIME_COMMAND_FSIZE_BYTES",
        "AGENT_RUNTIME_COMMAND_TIMEOUT_SECS",
    ] {
        for invalid in ["", "0", "-1", "1s", "18446744073709551616"] {
            let mut values = runtime_env();
            values.insert(name, invalid.to_string());
            let error = parse_runtime(&values).unwrap_err();
            assert!(error.contains(name), "{name}={invalid:?}: {error}");
        }
    }

    for name in [
        "AGENT_RUNTIME_FETCH_MAX_CONCURRENCY",
        "AGENT_RUNTIME_FETCH_MAX_REQUESTS",
        "AGENT_RUNTIME_FETCH_MAX_REQUEST_BYTES",
        "AGENT_RUNTIME_FETCH_MAX_RESPONSE_BYTES",
    ] {
        for invalid in ["", "0", "-1", "1s", "18446744073709551616"] {
            let mut values = runtime_env();
            values.insert("AGENT_RUNTIME_FETCH_ENABLED", "true".to_string());
            values.insert("AGENT_FETCH_SOCKET", absolute("fetch.sock"));
            values.insert("AGENT_FETCH_HMAC_KEY_FILE", absolute("fetch.key"));
            values.insert("AGENT_FETCH_POLICY_VERSION", "policy-v1".to_string());
            values.insert(name, invalid.to_string());
            assert!(parse_runtime(&values).unwrap_err().contains(name));
        }
    }

    let mut swap = runtime_env();
    swap.insert(
        "AGENT_RUNTIME_COMMAND_MEMORY_SWAP_MAX_BYTES",
        "0".to_string(),
    );
    assert_eq!(
        parse_runtime(&swap)
            .unwrap()
            .command_limits
            .memory_swap_max_bytes,
        0
    );
    for invalid in ["", "-1", "1s", "18446744073709551616"] {
        let mut values = runtime_env();
        values.insert(
            "AGENT_RUNTIME_COMMAND_MEMORY_SWAP_MAX_BYTES",
            invalid.to_string(),
        );
        assert!(
            parse_runtime(&values)
                .unwrap_err()
                .contains("AGENT_RUNTIME_COMMAND_MEMORY_SWAP_MAX_BYTES")
        );
    }
}

#[test]
fn runtime_config_rejects_invalid_addresses_paths_and_boolean() {
    for (name, invalid) in [
        ("AGENT_RUNTIME_ADDR", "not-an-address"),
        ("AGENT_RUNTIME_WORKSPACE_ROOT", ""),
        ("AGENT_RUNTIME_CGROUP_ROOT", "relative/cgroup"),
        ("AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT", "relative/aggregate"),
    ] {
        let mut values = runtime_env();
        values.insert(name, invalid.to_string());
        let error = parse_runtime(&values).unwrap_err();
        assert!(error.contains(name), "{name}={invalid:?}: {error}");
    }
    for (name, invalid) in [
        ("AGENT_FETCH_SOCKET", "relative/fetch.sock"),
        ("AGENT_FETCH_HMAC_KEY_FILE", "relative/fetch.key"),
        ("AGENT_RUNTIME_REQUIRE_FETCH_FOR_READINESS", "yes"),
    ] {
        let mut values = runtime_env();
        values.insert("AGENT_RUNTIME_FETCH_ENABLED", "true".to_string());
        values.insert("AGENT_FETCH_SOCKET", absolute("fetch.sock"));
        values.insert("AGENT_FETCH_HMAC_KEY_FILE", absolute("fetch.key"));
        values.insert("AGENT_FETCH_POLICY_VERSION", "policy-v1".to_string());
        values.insert(name, invalid.to_string());
        assert!(parse_runtime(&values).unwrap_err().contains(name));
    }
}

#[test]
fn malformed_optional_runtime_values_never_fall_back_to_defaults() {
    for (name, invalid) in [
        ("AGENT_RUNTIME_MAX_OUTPUT_CHARS", "many"),
        ("AGENT_RUNTIME_COMMAND_TIMEOUT_SECS", "2.5"),
        ("AGENT_RUNTIME_FETCH_ENABLED", "TRUE"),
        ("AGENT_RUNTIME_CONFIG_FILE", "relative.json"),
        ("AGENT_RUNTIME_BASH_SANDBOX", ""),
        ("AGENT_RUNTIME_BASH_SANDBOX", "none"),
        ("AGENT_RUNTIME_BASH_LANDLOCK", ""),
        ("AGENT_RUNTIME_BASH_LANDLOCK", "optional"),
    ] {
        let mut values = runtime_env();
        values.insert(name, invalid.to_string());
        assert!(parse_runtime(&values).unwrap_err().contains(name));
    }
    let mut values = runtime_env();
    values.insert("AGENT_RUNTIME_FETCH_ENABLED", "true".to_string());
    values.insert("AGENT_FETCH_SOCKET", absolute("fetch.sock"));
    values.insert("AGENT_FETCH_HMAC_KEY_FILE", absolute("fetch.key"));
    values.insert("AGENT_FETCH_POLICY_VERSION", "policy-v1".to_string());
    values.insert(
        "AGENT_RUNTIME_REQUIRE_FETCH_FOR_READINESS",
        "TRUE".to_string(),
    );
    assert!(
        parse_runtime(&values)
            .unwrap_err()
            .contains("AGENT_RUNTIME_REQUIRE_FETCH_FOR_READINESS")
    );
}

fn broker_env() -> HashMap<&'static str, String> {
    HashMap::from([
        ("AGENT_FETCH_SOCKET", absolute("broker.sock")),
        ("AGENT_FETCH_PEER_UID", "10001".to_string()),
        ("AGENT_FETCH_PEER_GID", "10001".to_string()),
        ("AGENT_FETCH_HMAC_KEY_FILE", absolute("broker.key")),
        (
            "AGENT_FETCH_DENY_CIDRS",
            "10.0.0.0/8,127.0.0.0/8,::1/128".to_string(),
        ),
        (
            "AGENT_FETCH_DNS_SERVERS",
            "1.1.1.1:53,[2606:4700:4700::1111]:53".to_string(),
        ),
        ("AGENT_FETCH_AUDIT_PATH", absolute("audit.jsonl")),
        ("AGENT_FETCH_POLICY_VERSION", "policy-v1".to_string()),
    ])
}

#[test]
fn broker_config_remains_strict_for_paths_lists_durations_and_limits() {
    for (name, invalid) in [
        ("AGENT_FETCH_SOCKET", "relative.sock"),
        ("AGENT_FETCH_HMAC_KEY_FILE", "relative.key"),
        ("AGENT_FETCH_AUDIT_PATH", "relative.jsonl"),
        ("AGENT_FETCH_DENY_CIDRS", "10.0.0.1"),
        ("AGENT_FETCH_DNS_SERVERS", "1.1.1.1"),
        ("AGENT_FETCH_DNS_TIMEOUT_MS", "1s"),
        ("AGENT_FETCH_CONNECT_TIMEOUT_MS", "0"),
        ("AGENT_FETCH_MAX_CONCURRENCY", "65536"),
        ("AGENT_FETCH_POLICY_VERSION", ""),
    ] {
        let mut values = broker_env();
        values.insert(name, invalid.to_string());
        let error = BrokerConfig::from_env(|key| values.get(key).cloned()).unwrap_err();
        assert!(
            error.to_string().contains(name),
            "{name}={invalid:?}: {error}"
        );
    }
}

#[test]
fn config_debug_output_redacts_runtime_authentication_secret() {
    let config = parse_runtime(&runtime_env()).unwrap();
    let debug = format!("{config:?}");
    assert!(!debug.contains("runtime-secret"));
    assert!(debug.contains("[REDACTED]"));
}

#[cfg(unix)]
#[test]
fn roots_are_replaced_by_their_real_paths() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    std::fs::create_dir_all(base.join("release-1/skills")).unwrap();
    std::os::unix::fs::symlink("release-1", base.join("current")).unwrap();
    let mut values = runtime_env();
    let path = |path: &str| base.join(path).display().to_string();
    values.insert("AGENT_RUNTIME_WORKSPACE_ROOT", path("current/workspaces"));
    values.insert(
        "AGENT_RUNTIME_SKILLS_ROOT",
        path("current/../current/skills"),
    );

    let mut config = parse_runtime(&values).unwrap();
    config.resolve_roots().unwrap();
    assert_eq!(config.workspace_root, base.join("release-1/workspaces"));
    assert!(config.workspace_root.is_dir());
    assert_eq!(config.skills_root, Some(base.join("release-1/skills")));

    values.insert("AGENT_RUNTIME_SKILLS_ROOT", "missing".to_string());
    let mut config = parse_runtime(&values).unwrap();
    config.resolve_roots().unwrap();
    let missing = std::env::current_dir().unwrap().join("missing");
    assert_eq!(config.skills_root, Some(missing));

    std::fs::write(base.join("file"), b"").unwrap();
    values.insert("AGENT_RUNTIME_WORKSPACE_ROOT", path("file"));
    let error = parse_runtime(&values).unwrap().resolve_roots().unwrap_err();
    assert!(error.to_string().contains(&path("file")), "{error}");
}
