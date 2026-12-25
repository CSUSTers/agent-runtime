use std::{
    collections::BTreeMap,
    fmt::{Display, Write as _},
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// A number that only grows. To add one, declare it here, list it in `COUNTERS`, and call
/// `state.metrics.increment(&metrics::NAME, &[label values])` where the event happens.
///
/// Label values must come from a small fixed set. Never use a namespace, a run_id or a path.
pub(crate) struct Counter {
    name: &'static str,
    help: &'static str,
    labels: &'static [&'static str],
}

pub(crate) const REQUESTS: Counter = Counter {
    name: "agent_runtime_requests_total",
    help: "Finished requests by endpoint and error code; the code of a success is ok.",
    labels: &["op", "code"],
};

pub(crate) const COMMANDS: Counter = Counter {
    name: "agent_runtime_commands_total",
    help: "Started commands of /v1/bash and /v1/exec by the way they ended.",
    labels: &["result"],
};

const COUNTERS: &[&Counter] = &[&REQUESTS, &COMMANDS];

const DURATION_NAME: &str = "agent_runtime_request_duration_seconds";
const DURATION_BUCKETS: [f64; 11] = [
    0.005, 0.025, 0.1, 0.25, 1.0, 2.5, 10.0, 30.0, 60.0, 120.0, 600.0,
];

/// The numbers that `/metrics` reports and that no other part of the state already knows.
#[derive(Default)]
pub struct Metrics {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// By counter name and rendered labels.
    counters: BTreeMap<(&'static str, String), u64>,
    durations: BTreeMap<String, Histogram>,
}

#[derive(Default)]
struct Histogram {
    buckets: [u64; DURATION_BUCKETS.len()],
    sum: f64,
    count: u64,
}

impl Metrics {
    pub(crate) fn increment(&self, counter: &Counter, label_values: &[&str]) {
        debug_assert_eq!(counter.labels.len(), label_values.len(), "{}", counter.name);
        let labels = counter
            .labels
            .iter()
            .zip(label_values)
            .map(|(name, value)| format!("{name}=\"{value}\""))
            .collect::<Vec<_>>()
            .join(",");
        *self
            .inner()
            .counters
            .entry((counter.name, labels))
            .or_default() += 1;
    }

    pub(crate) fn observe_request(&self, op: &str, duration: Duration) {
        let seconds = duration.as_secs_f64();
        let mut inner = self.inner();
        let histogram = inner.durations.entry(op.to_string()).or_default();
        for (count, limit) in histogram.buckets.iter_mut().zip(DURATION_BUCKETS) {
            *count += u64::from(seconds <= limit);
        }
        histogram.sum += seconds;
        histogram.count += 1;
    }

    /// Writes the counters and the request durations in the Prometheus text format.
    pub(crate) fn render(&self, out: &mut String) {
        let inner = self.inner();
        for counter in COUNTERS {
            write_header(out, "counter", counter.name, counter.help);
            for ((name, labels), value) in &inner.counters {
                if *name == counter.name {
                    write_sample(out, name, labels, value);
                }
            }
        }
        write_header(
            out,
            "histogram",
            DURATION_NAME,
            "Time until the response starts, by endpoint.",
        );
        for (op, histogram) in &inner.durations {
            let bucket = format!("{DURATION_NAME}_bucket");
            for (limit, count) in DURATION_BUCKETS.iter().zip(histogram.buckets) {
                write_sample(out, &bucket, &format!("op=\"{op}\",le=\"{limit}\""), count);
            }
            let labels = format!("op=\"{op}\"");
            write_sample(
                out,
                &bucket,
                &format!("{labels},le=\"+Inf\""),
                histogram.count,
            );
            write_sample(out, &format!("{DURATION_NAME}_sum"), &labels, histogram.sum);
            write_sample(
                out,
                &format!("{DURATION_NAME}_count"),
                &labels,
                histogram.count,
            );
        }
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Writes a metric without labels. `kind` is `gauge` or `counter`.
pub(crate) fn write_value(
    out: &mut String,
    kind: &str,
    name: &str,
    help: &str,
    value: impl Display,
) {
    write_header(out, kind, name, help);
    write_sample(out, name, "", value);
}

fn write_header(out: &mut String, kind: &str, name: &str, help: &str) {
    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
}

fn write_sample(out: &mut String, name: &str, labels: &str, value: impl Display) {
    let _ = if labels.is_empty() {
        writeln!(out, "{name} {value}")
    } else {
        writeln!(out, "{name}{{{labels}}} {value}")
    };
}
