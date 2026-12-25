//! The broker writes its log to stderr.

use std::{
    collections::BTreeMap,
    fmt::Display,
    io::Write as _,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

const REPEAT_INTERVAL: Duration = Duration::from_secs(10);

struct Repeats {
    written_at: Instant,
    left_out: u64,
}

static REPEATS: Mutex<BTreeMap<&'static str, Repeats>> = Mutex::new(BTreeMap::new());

pub fn line(text: impl Display) {
    // In one piece, so that lines of several requests do not mix. Unlike eprintln!, this does not
    // panic if nobody reads the log any more.
    let line = format!("agent-fetch-broker: {text}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// For events that requests can cause. The same event is written once in ten seconds, whatever
/// its details are. They must not contain tokens, header values or complete URLs.
pub(crate) fn event(event: &'static str, details: impl Display) {
    let now = Instant::now();
    let left_out = {
        let mut repeats = REPEATS.lock().unwrap_or_else(PoisonError::into_inner);
        match repeats.get_mut(event) {
            Some(last) if now.duration_since(last.written_at) < REPEAT_INTERVAL => {
                last.left_out += 1;
                return;
            }
            last => {
                let left_out = last.map_or(0, |last| last.left_out);
                repeats.insert(
                    event,
                    Repeats {
                        written_at: now,
                        left_out: 0,
                    },
                );
                left_out
            }
        }
    };
    if left_out == 0 {
        line(format_args!("{event}: {details}"));
    } else {
        line(format_args!(
            "{event}: {details} ({left_out} more since the last message)"
        ));
    }
}

/// From now on, a panic is one line of the log like any other event.
pub fn log_panics() {
    std::panic::set_hook(Box::new(|panic| {
        event("internal error", panic.to_string().replace('\n', " "));
    }));
}

#[cfg(test)]
mod tests {
    use super::log_panics;

    #[test]
    fn a_panic_is_one_line_of_the_log() {
        // The log belongs to the whole process, so the test runs itself again in a new one.
        const CHILD: &str = "TEST_PANIC";
        if std::env::var_os(CHILD).is_some() {
            log_panics();
            std::thread::spawn(|| panic!("for\nthe log"))
                .join()
                .unwrap_err();
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fetch_broker::log::tests::a_panic_is_one_line_of_the_log",
            ])
            .arg("--nocapture")
            .env(CHILD, "")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let lines = stderr.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 1, "{stderr}");
        assert!(
            lines[0].starts_with("agent-fetch-broker: internal error: panicked at "),
            "{stderr}"
        );
        assert!(lines[0].ends_with(": for the log"), "{stderr}");
    }
}
