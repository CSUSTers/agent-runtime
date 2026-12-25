use agent_runtime::{background::ExecLimits, config::RuntimeConfig};
use std::time::Duration;

fn parse(name: &str, value: &str) -> Result<ExecLimits, String> {
    RuntimeConfig::from_env(|key| {
        let value = match key {
            "AGENT_RUNTIME_WORKSPACE_MAX_BYTES" => "1000",
            "AGENT_RUNTIME_TOKEN" => "token",
            "AGENT_RUNTIME_BASH_ENABLED" => "false",
            _ => return (key == name).then(|| value.to_string()),
        };
        Some(value.to_string())
    })
    .map(|config| config.exec_limits)
    .map_err(|error| error.to_string())
}

#[test]
fn every_limit_can_be_changed() {
    let defaults = ExecLimits {
        max_per_namespace: 2,
        timeout: Duration::from_secs(3600),
        idle_timeout: Some(Duration::from_secs(600)),
        output_bytes: 1 << 20,
        retention: Duration::from_secs(300),
        max_ended: 64,
    };
    assert_eq!(parse("", "").unwrap(), defaults);
    let one = Duration::from_secs(1);
    #[rustfmt::skip]
    let cases = [
        ("MAX_PER_NAMESPACE", 1024, ExecLimits { max_per_namespace: 1, ..defaults }),
        ("TIMEOUT_SECS", 86400, ExecLimits { timeout: one, ..defaults }),
        ("IDLE_SECS", 86400, ExecLimits { idle_timeout: Some(one), ..defaults }),
        ("OUTPUT_BYTES", 16 << 20, ExecLimits { output_bytes: 1, ..defaults }),
        ("RETENTION_SECS", 86400, ExecLimits { retention: one, ..defaults }),
        ("MAX_ENDED", 1024, ExecLimits { max_ended: 1, ..defaults }),
    ];
    for (name, maximum, limits) in cases {
        let name = format!("AGENT_RUNTIME_EXEC_{name}");
        assert_eq!(parse(&name, "1").unwrap(), limits, "{name}");
        parse(&name, &maximum.to_string()).unwrap();
        let error = parse(&name, &(maximum + 1).to_string()).unwrap_err();
        assert!(error.contains(&name), "{error}");
        let zero = parse(&name, "0");
        assert_eq!(zero.is_ok(), name.ends_with("IDLE_SECS"), "{name}");
    }
    let limits = parse("AGENT_RUNTIME_EXEC_IDLE_SECS", "0").unwrap();
    assert_eq!(limits.idle_timeout, None);
}
