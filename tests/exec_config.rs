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
    let defaults = parse("", "").unwrap();
    let one = Duration::from_secs(1);
    #[rustfmt::skip]
    let cases = [
        ("TIMEOUT_SECS", ExecLimits { timeout: one, ..defaults }),
        ("IDLE_SECS", ExecLimits { idle_timeout: Some(one), ..defaults }),
        ("OUTPUT_BYTES", ExecLimits { output_bytes: 1, ..defaults }),
        ("RETENTION_SECS", ExecLimits { retention: one, ..defaults }),
        ("MAX_ENDED", ExecLimits { max_ended: 1, ..defaults }),
    ];
    for (name, limits) in cases {
        let name = format!("AGENT_RUNTIME_EXEC_{name}");
        assert_eq!(parse(&name, "1").unwrap(), limits, "{name}");
    }
    let limits = parse("AGENT_RUNTIME_EXEC_IDLE_SECS", "0").unwrap();
    assert_eq!(limits.idle_timeout, None);
}
