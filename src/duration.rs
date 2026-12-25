use std::time::Duration;

/// Parses a number of seconds like `30` or `1.5`, or numbers with the units `ms`, `s`, `m` and `h`
/// like `1.5s` and `1m30s`. Go prints its durations in this way. A value that is too large for a
/// duration becomes the largest one, because every caller has a maximum.
pub(crate) fn parse_duration(raw: &str) -> Option<Duration> {
    let is_number = |char: char| char.is_ascii_digit() || char == '.';
    let duration = |number: &str, unit: f64| {
        let seconds = number.parse::<f64>().ok()? * unit;
        Some(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
    };
    if raw.chars().all(is_number) {
        return duration(raw, 1.0);
    }
    let mut total = Duration::ZERO;
    let mut rest = raw;
    while !rest.is_empty() {
        let (number, after) = rest.split_at(rest.find(|char| !is_number(char))?);
        let (unit, next) = after.split_at(after.find(is_number).unwrap_or(after.len()));
        let unit = match unit {
            "ms" => 0.001,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        total = total.saturating_add(duration(number, unit)?);
        rest = next;
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_have_common_units() {
        for (raw, milliseconds) in [
            ("30", 30_000),
            ("1.5", 1500),
            ("500ms", 500),
            ("1.5s", 1500),
            ("2m", 120_000),
            ("1m0s", 60_000),
            ("0m1s", 1000),
            ("1h2m3.5s", 3_723_500),
        ] {
            assert_eq!(
                parse_duration(raw),
                Some(Duration::from_millis(milliseconds)),
                "{raw}"
            );
        }
        for raw in ["99999999999999999999999", "99999999999999999999999h"] {
            assert_eq!(parse_duration(raw), Some(Duration::MAX), "{raw}");
        }
        for raw in [
            "",
            ".",
            "90 seconds",
            "-5s",
            "-5",
            "1sec",
            "s",
            ".s",
            "1.2.3s",
            "1s30",
            "infs",
            "NaNs",
            "1e3s",
        ] {
            assert_eq!(parse_duration(raw), None, "{raw}");
        }
    }
}
