use super::*;
use regex::bytes::Regex;
use std::{
    io::{self, Cursor, Read},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[test]
fn bounded_read_returns_partial_utf8_text_with_one_marker() {
    let mut reader = Cursor::new("你好hello".as_bytes());

    let text = read_text_bounded_cancellable(&mut reader, 4, &AtomicBool::new(false)).unwrap();

    assert!(text.truncated);
    assert_eq!(text.text, format!("你{TRUNCATION_MARKER}"));
    assert_eq!(text.text.matches(TRUNCATION_MARKER).count(), 1);
}

#[test]
fn bounded_read_does_not_consume_the_full_large_source() {
    struct CountingReader {
        bytes: usize,
        reads: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.bytes == 0 {
                return Ok(0);
            }
            let read = self.bytes.min(buffer.len());
            buffer[..read].fill(b'x');
            self.bytes -= read;
            self.reads.fetch_add(read, Ordering::SeqCst);
            Ok(read)
        }
    }

    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut reader = CountingReader {
        bytes: 1024 * 1024,
        reads: Arc::clone(&reads),
    };

    let text = read_text_bounded_cancellable(&mut reader, 16, &AtomicBool::new(false)).unwrap();

    assert!(text.truncated);
    assert!(reads.load(Ordering::SeqCst) <= 20);
    assert!(reads.load(Ordering::SeqCst) < 1024 * 1024);
}

struct Search {
    text: String,
    limits: Vec<SearchLimit>,
}

fn search(source: &[u8], pattern: &str, limits: ScanLimits, output_limit: usize) -> Search {
    let mut budget = ScanBudget::new(limits, Arc::new(AtomicBool::new(false)));
    let mut output = String::new();
    grep_reader_bounded(
        &mut Cursor::new(source),
        "/f",
        &Regex::new(pattern).unwrap(),
        &mut budget,
        &mut output,
        output_limit,
    )
    .unwrap();
    let output = finish_grep_output(output, &mut budget, output_limit);
    assert_eq!(output.truncated, !budget.limits_hit().is_empty());
    assert_eq!(output.truncated, output.text.ends_with(TRUNCATION_MARKER));
    assert!(output.text.matches(TRUNCATION_MARKER).count() <= 1);
    assert!(output.text.len() <= output_limit);
    Search {
        text: output.text,
        limits: budget.limits_hit().iter().copied().collect(),
    }
}

#[test]
fn grep_stops_at_byte_and_elapsed_budgets() {
    let limits = ScanLimits {
        max_scanned_bytes: 8,
        ..ScanLimits::grep()
    };
    let result = search(b"needle\nneedle\n", "needle", limits, 1000);
    assert_eq!(result.limits, [SearchLimit::Bytes]);
    assert_eq!(
        result.text,
        "/f:1:needle\n\n[search incomplete: stopped after 32 MiB]\n[truncated]"
    );

    let limits = ScanLimits {
        max_elapsed: Duration::ZERO,
        ..ScanLimits::grep()
    };
    let result = search(b"needle\n", "needle", limits, 1000);
    assert_eq!(result.limits, [SearchLimit::Time]);
}

#[test]
fn grep_entry_budget_counts_skipped_entries() {
    let mut budget = ScanBudget::new(
        ScanLimits {
            max_entries: 1,
            ..ScanLimits::grep()
        },
        Arc::new(AtomicBool::new(false)),
    );

    assert!(budget.enter_entry());
    assert!(!budget.enter_entry());
    assert!(budget.stopped());
    assert_eq!(
        budget.limits_hit().iter().collect::<Vec<_>>(),
        [&SearchLimit::Entries]
    );
}

#[test]
fn grep_output_with_its_note_fits_into_the_limit() {
    let source = "needle\n".repeat(1000);
    for limit in [30, 200, 1000, 12_000] {
        let result = search(source.as_bytes(), "needle", ScanLimits::grep(), limit);
        assert_eq!(result.limits, [SearchLimit::Output], "{limit}");
        assert!(result.text.starts_with("/f:1:needle\n"), "{limit}");
    }
    // The matches alone fit, but not together with the note about the long line.
    let mut source = b"needle\n".repeat(16);
    source.extend(vec![b'x'; GREP_MAX_LINE_BYTES + 1]);
    let result = search(&source, "needle", ScanLimits::grep(), 220);
    assert_eq!(result.limits, [SearchLimit::LongLine, SearchLimit::Output]);
    let result = search(&source, "needle", ScanLimits::grep(), 500);
    assert_eq!(result.limits, [SearchLimit::LongLine]);
    assert!(result.text.contains("/f:16:needle\n"));
}

#[test]
fn grep_searches_the_start_of_long_lines_and_all_following_lines() {
    let long = "x".repeat(GREP_MAX_LINE_BYTES);
    for (source, expected) in [
        (format!("needle{long}\nneedle 2\nneedle 3"), vec![1, 2, 3]),
        (format!("{long}needle\nneedle 2"), vec![2]),
        (format!("needle{long}"), vec![1]),
    ] {
        let result = search(source.as_bytes(), "needle", ScanLimits::grep(), 10_000);
        assert_eq!(result.limits, [SearchLimit::LongLine]);
        let lines = result
            .text
            .lines()
            .filter_map(|line| line.strip_prefix("/f:")?.split(':').next()?.parse().ok())
            .collect::<Vec<i32>>();
        assert_eq!(lines, expected);
    }
}

#[test]
fn grep_shows_the_part_of_a_long_line_around_the_match() {
    let around = "名".repeat(2000);
    let result = search(
        format!("{around}needle{around}\n").as_bytes(),
        "needle",
        ScanLimits::grep(),
        10_000,
    );
    assert!(result.limits.is_empty());
    let shown = result.text.strip_prefix("/f:1:...").unwrap();
    let shown = shown.strip_suffix("...\n").unwrap();
    assert!(shown.contains("needle") && !shown.contains('\u{fffd}'));
    assert!((GREP_MAX_SHOWN_BYTES - 5..=GREP_MAX_SHOWN_BYTES + 5).contains(&shown.len()));

    for (source, start, end) in [
        (format!("needle{around}"), "/f:1:needle名", "名...\n"),
        (format!("{around}needle"), "/f:1:...名", "名needle\n"),
    ] {
        let result = search(source.as_bytes(), "needle", ScanLimits::grep(), 10_000);
        assert!(result.text.starts_with(start) && result.text.ends_with(end));
        assert!(!result.text.contains('\u{fffd}'));
    }
}

#[test]
fn grep_finds_matches_in_lines_that_are_not_utf8() {
    let source = b"needle \xd6\xd0\r\n\xffneedle\nbinary\0needle\nother \xff\n";
    let result = search(source, "needle", ScanLimits::grep(), 1000);
    assert_eq!(
        result.text,
        "/f:1:needle \u{fffd}\u{fffd}\n/f:2:\u{fffd}needle\n/f:3:[binary data]\n"
    );
}

#[test]
fn canceled_scan_stops_at_the_next_entry() {
    let is_canceled = Arc::new(AtomicBool::new(true));
    let mut budget = ScanBudget::new(ScanLimits::grep(), is_canceled);

    assert!(!budget.enter_entry());

    assert!(budget.stopped());
    assert!(budget.limits_hit().is_empty());
}

#[tokio::test]
async fn dropping_cancellable_worker_notifies_the_blocking_closure() {
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel();
    let worker = spawn_cancellable_blocking(move |cancel| {
        started_tx.send(()).unwrap();
        while !cancel.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        stopped_tx.send(()).unwrap();
    });

    tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
        .await
        .unwrap();
    drop(worker);
    stopped_rx.await.unwrap();
}

#[test]
fn lines_far_from_the_beginning_are_not_searched_forever() {
    let source = "line\n".repeat(1000);
    let limits = ScanLimits {
        max_scanned_bytes: 4000,
        ..ScanLimits::lines()
    };
    let read = |start_line| {
        let mut budget = ScanBudget::new(limits, Arc::new(AtomicBool::new(false)));
        read_lines(&mut Cursor::new(&source), start_line, 1, 100, &mut budget)
    };
    assert_eq!(read(1).unwrap().text, "line\n");
    for start_line in [900, -1] {
        assert_eq!(
            read(start_line).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
    }
}
