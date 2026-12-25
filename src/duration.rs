use std::time::Duration;

/// Parses a number of seconds, or numbers with the units `ms`, `s`, `m` and `h` like `1.5s` and
/// `1m30s`. Go prints its durations in this way.
pub(crate) fn parse_duration(raw: &str) -> Option<Duration> {
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let is_number = |char: char| char.is_ascii_digit() || char == '.';
    let mut total = Duration::ZERO;
    let mut rest = raw;
    while !rest.is_empty() {
        let (number, after) = rest.split_at(rest.find(|char| !is_number(char))?);
        let (unit, next) = after.split_at(after.find(is_number).unwrap_or(after.len()));
        let seconds = match unit {
            "ms" => 0.001,
            "s" => 1.0,
            "m" => 60.0,
            "h" => 3600.0,
            _ => return None,
        };
        let part = Duration::try_from_secs_f64(number.parse::<f64>().ok()? * seconds).ok()?;
        total = total.checked_add(part)?;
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
        for raw in [
            "90 seconds",
            "-5s",
            "-5",
            "1sec",
            "1.5",
            "s",
            ".s",
            "1.2.3s",
            "1s30",
            "infs",
            "NaNs",
            "1e3s",
            "99999999999999999999999s",
        ] {
            assert_eq!(parse_duration(raw), None, "{raw}");
        }
    }
}
