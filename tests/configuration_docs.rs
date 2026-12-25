//! Compares docs/configuration.md and the files for deployments with what the programs read.

use agent_runtime::{config::RuntimeConfig, fetch_broker::BrokerConfig};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

const DOCUMENT: &str = include_str!("../docs/configuration.md");

type Values = BTreeMap<String, String>;
/// Returns the debug output of the configuration.
type Parse = fn(&dyn Fn(&str) -> Option<String>) -> Result<String, String>;

struct Program {
    heading: &'static str,
    required: Values,
    parse: Parse,
}

fn values(pairs: &[(&str, &str)]) -> Values {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

/// With every feature switched on, so that all variables are read.
fn programs() -> [Program; 2] {
    let shared = [
        ("AGENT_FETCH_SOCKET", "/run/fetch.sock"),
        ("AGENT_FETCH_HMAC_KEY_FILE", "/run/fetch.key"),
        ("AGENT_FETCH_POLICY_VERSION", "1"),
    ];
    let mut runtime = values(&[
        ("AGENT_RUNTIME_TOKEN", "token"),
        ("AGENT_RUNTIME_WORKSPACE_MAX_BYTES", "1000000"),
        ("AGENT_RUNTIME_CGROUP_AGGREGATE_ROOT", "/cgroup"),
        ("AGENT_RUNTIME_CGROUP_ROOT", "/cgroup/commands"),
        ("AGENT_RUNTIME_FETCH_ENABLED", "true"),
    ]);
    let mut broker = values(&[
        ("AGENT_FETCH_PEER_UID", "10001"),
        ("AGENT_FETCH_PEER_GID", "10001"),
        ("AGENT_FETCH_DNS_SERVERS", "192.0.2.53:53"),
        ("AGENT_FETCH_AUDIT_PATH", "/run/audit.jsonl"),
    ]);
    runtime.extend(values(&shared));
    broker.extend(values(&shared));
    [
        Program {
            heading: "runtime",
            required: runtime,
            parse: parse_runtime,
        },
        Program {
            heading: "broker",
            required: broker,
            parse: parse_broker,
        },
    ]
}

fn parse_runtime(get: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    RuntimeConfig::from_env(get)
        .map(|config| format!("{config:?}"))
        .map_err(|error| error.to_string())
}

fn parse_broker(get: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    BrokerConfig::from_env(get)
        .map(|config| format!("{config:?}"))
        .map_err(|error| error.to_string())
}

impl Program {
    fn with(&self, name: &str, value: &str) -> Result<String, String> {
        let mut values = self.required.clone();
        values.insert(name.to_string(), value.to_string());
        (self.parse)(&|name| values.get(name).cloned())
    }

    fn names(&self) -> BTreeSet<String> {
        let names = RefCell::new(BTreeSet::new());
        (self.parse)(&|name| {
            names.borrow_mut().insert(name.to_string());
            self.required.get(name).cloned()
        })
        .unwrap();
        names.into_inner()
    }

    /// The cells of the table rows in the section of this program.
    fn rows(&self) -> Vec<Vec<&'static str>> {
        let (_, section) = DOCUMENT
            .split_once(&format!("\n## {}\n", self.heading))
            .unwrap();
        let section = section.split("\n## ").next().unwrap();
        section
            .lines()
            .filter(|line| line.starts_with("| `AGENT_"))
            .map(|line| {
                let cells = line.trim_matches('|').split('|');
                cells.map(str::trim).collect::<Vec<_>>()
            })
            .collect()
    }
}

fn code(cell: &str) -> Option<&str> {
    cell.strip_prefix('`')?.strip_suffix('`')
}

#[test]
fn the_tables_contain_exactly_the_variables_of_the_programs() {
    for program in programs() {
        let rows = program.rows();
        let documented = rows
            .iter()
            .map(|cells| code(cells[0]).unwrap().to_string())
            .collect::<BTreeSet<_>>();
        assert_eq!(documented, program.names(), "{}", program.heading);
        assert_eq!(documented.len(), rows.len(), "a variable has two rows");
    }
}

#[test]
fn the_documented_defaults_and_ranges_apply() {
    for program in programs() {
        for cells in program.rows() {
            let [name, default, range, _] = cells[..] else {
                panic!("{cells:?}");
            };
            let name = code(name).unwrap();
            if default.ends_with("必填") {
                let error = program.with(name, "").unwrap_err();
                assert!(error.contains(name), "{name}: {error}");
            } else if let Some(default) = code(default).filter(|value| !value.contains('<')) {
                let mut without = program.required.clone();
                without.remove(name);
                let unset = (program.parse)(&|name| without.get(name).cloned()).unwrap();
                assert_eq!(program.with(name, default).unwrap(), unset, "{name}");
            }
            let Some((minimum, maximum)) = range
                .rsplit(' ')
                .next()
                .and_then(|range| range.split_once('–'))
            else {
                continue;
            };
            let (minimum, maximum) = (
                minimum.parse::<u64>().unwrap(),
                maximum.parse::<u64>().unwrap(),
            );
            for allowed in [minimum, maximum] {
                let result = program.with(name, &allowed.to_string());
                assert!(result.is_ok(), "{name}={allowed}: {result:?}");
            }
            let below = minimum.checked_sub(1).map(|value| value.to_string());
            for refused in below.into_iter().chain([(maximum + 1).to_string()]) {
                let error = program.with(name, &refused).unwrap_err();
                assert!(error.contains(name), "{name}={refused}: {error}");
            }
        }
    }
}

/// `NAME=value`, also commented out as `#NAME=value`.
fn example(contents: &str) -> Values {
    contents
        .lines()
        .filter_map(|line| line.trim_start_matches('#').split_once('='))
        .filter(|(name, _)| name.starts_with("AGENT_"))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

fn compose_environment(contents: &str, service: &str) -> Values {
    let compose = serde_saphyr::from_str::<serde_json::Value>(contents).unwrap();
    let environment = compose["services"][service]["environment"]
        .as_object()
        .unwrap();
    environment
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_string()))
        .collect()
}

#[test]
fn the_files_for_deployments_use_existing_variables_and_valid_values() {
    let fetch = include_str!("../docker-compose.fetch.yml");
    let mut runtime = example(include_str!("../deploy/runtime.env.example"));
    runtime.insert("AGENT_RUNTIME_TOKEN".into(), "token".into());
    // Fetch is switched on by the second compose file.
    runtime.extend(compose_environment(
        include_str!("../docker-compose.yml"),
        "agent-runtime",
    ));
    runtime.extend(compose_environment(fetch, "agent-runtime"));
    runtime.remove("AGENT_RUNTIME_ADMIN_TOKEN");
    let mut broker = example(include_str!("../deploy/broker.env.example"));
    broker.extend(compose_environment(fetch, "agent-fetch-broker"));
    // The file does not exist here, tests/fetch_named_policies.rs covers its format.
    broker.remove("AGENT_FETCH_POLICY_FILE");

    for (program, values) in programs().into_iter().zip([runtime, broker]) {
        (program.parse)(&|name| values.get(name).cloned()).unwrap();
        let names = program.names();
        for name in values.keys() {
            assert!(names.contains(name), "{name} is unknown");
        }
    }
}
