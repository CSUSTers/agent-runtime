use agent_runtime::{
    cgroup::{CgroupMode, CgroupTopologyConfig},
    config::RuntimeConfig,
};
use std::time::Duration;

fn parse(values: &[(&str, &str)]) -> Result<RuntimeConfig, String> {
    let fixed = [
        ("AGENT_RUNTIME_WORKSPACE_MAX_BYTES", "1000"),
        ("AGENT_RUNTIME_TOKEN", "token"),
    ];
    RuntimeConfig::from_env(|key| {
        let mut all = values.iter().chain(&fixed);
        all.find(|(name, _)| *name == key)
            .map(|(_, value)| value.to_string())
    })
    .map_err(|error| error.to_string())
}

fn parse_delegated(values: &[(&str, &str)]) -> Result<RuntimeConfig, String> {
    parse(&[&[("AGENT_RUNTIME_CGROUP_MODE", "delegated")], values].concat())
}

#[test]
fn limits_can_be_raised_above_their_defaults() {
    let config = parse_delegated(&[
        ("AGENT_RUNTIME_COMMAND_TIMEOUT_SECS", "86400"),
        ("AGENT_RUNTIME_COMMAND_PIDS_MAX", "4096"),
        ("AGENT_RUNTIME_COMMAND_MEMORY_MAX_BYTES", "8589934592"),
        ("AGENT_RUNTIME_COMMAND_MEMORY_SWAP_MAX_BYTES", "1"),
        ("AGENT_RUNTIME_COMMAND_CPU_QUOTA_US", "1000000"),
        ("AGENT_RUNTIME_COMMAND_CPU_PERIOD_US", "1000"),
        ("AGENT_RUNTIME_COMMAND_NPROC", "4096"),
        ("AGENT_RUNTIME_COMMAND_NOFILE", "65536"),
        ("AGENT_RUNTIME_COMMAND_FSIZE_BYTES", "68719476736"),
        ("AGENT_RUNTIME_MAX_CONCURRENT_COMMANDS", "2"),
        ("AGENT_RUNTIME_MAX_COMMANDS_PER_NAMESPACE", "1"),
    ])
    .unwrap();
    assert_eq!(config.command_timeout, Duration::from_secs(86400));
    assert_eq!(config.command_limits.pids_max, 4096);
    assert_eq!(config.command_limits.memory_max_bytes, 8 << 30);
    assert_eq!(config.command_limits.cpu_quota_us, 1_000_000);
    assert_eq!(config.command_nproc, Some(4096));
    assert_eq!(config.command_nofile, 65536);
    assert_eq!(config.max_concurrent_commands, Some(2));
    assert_eq!(config.max_commands_per_namespace, Some(1));
}

#[test]
fn values_outside_the_range_are_rejected_with_the_range() {
    for (name, value, range) in [
        (
            "AGENT_RUNTIME_COMMAND_TIMEOUT_SECS",
            "86401",
            "between 1 and 86400",
        ),
        (
            "AGENT_RUNTIME_COMMAND_CPU_PERIOD_US",
            "500",
            "between 1000 and 1000000",
        ),
        (
            "AGENT_RUNTIME_COMMAND_CPU_PERIOD_US",
            "1000001",
            "between 1000 and 1000000",
        ),
        (
            "AGENT_RUNTIME_COMMAND_CPU_QUOTA_US",
            "999",
            "between 1000 and",
        ),
        (
            "AGENT_RUNTIME_MAX_CONCURRENT_COMMANDS",
            "0",
            "between 1 and 1024",
        ),
        ("AGENT_RUNTIME_COMMAND_NPROC", "0", "between 1 and"),
    ] {
        let error = parse_delegated(&[(name, value)]).unwrap_err();
        assert!(error.contains(name) && error.contains(range), "{error}");
    }
}

#[test]
fn default_cpu_budget_is_what_the_timeout_and_the_quota_allow() {
    for (timeout, quota, budget) in [
        ("120", "100000", Duration::from_secs(120)),
        ("20", "400000", Duration::from_secs(80)),
        ("3", "150000", Duration::from_millis(4500)),
    ] {
        let config = parse_delegated(&[
            ("AGENT_RUNTIME_COMMAND_TIMEOUT_SECS", timeout),
            ("AGENT_RUNTIME_COMMAND_CPU_QUOTA_US", quota),
        ])
        .unwrap();
        assert_eq!(config.command_limits.cpu_budget, budget);
    }
    let config = parse_delegated(&[("AGENT_RUNTIME_COMMAND_CPU_BUDGET_SECS", "7")]).unwrap();
    assert_eq!(config.command_limits.cpu_budget, Duration::from_secs(7));
}

#[test]
fn cgroup_paths_are_needed_only_in_external_mode() {
    assert_eq!(
        parse_delegated(&[]).unwrap().cgroup,
        Some(CgroupMode::Delegated)
    );
    let paths = [
        ("AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT", "/parent"),
        ("AGENT_RUNTIME_CGROUP_ROOT", "/parent/commands"),
    ];
    assert_eq!(
        parse(&paths).unwrap().cgroup,
        Some(CgroupMode::External(CgroupTopologyConfig {
            aggregate_root: "/parent".into(),
            commands_root: "/parent/commands".into(),
        }))
    );
    assert!(!parse(&paths).unwrap().allow_unlimited_parent);
    assert!(parse(&[]).unwrap_err().contains(paths[0].0));
    let error = parse(&[("AGENT_RUNTIME_CGROUP_MODE", "auto")]).unwrap_err();
    assert!(error.contains("external or delegated"), "{error}");
}

#[test]
fn disabled_bash_needs_no_cgroup_and_allows_no_fetch() {
    let disabled = ("AGENT_RUNTIME_BASH_ENABLED", "false");
    assert_eq!(parse(&[disabled]).unwrap().cgroup, None);
    let error = parse(&[disabled, ("AGENT_RUNTIME_FETCH_ENABLED", "true")]).unwrap_err();
    assert!(error.contains("AGENT_RUNTIME_BASH_ENABLED"), "{error}");
}
