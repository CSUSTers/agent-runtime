use super::{OutputStream::*, *};

fn chunks(output: &NewOutput) -> Vec<(OutputStream, String)> {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let chunks = output.chunks.iter();
    chunks
        .map(|(stream, bytes)| (*stream, text(bytes)))
        .collect()
}

#[test]
fn every_read_returns_only_what_is_new() {
    let output = LiveOutput::new(1000);
    let start = OutputCursor::default();
    output.push(Stdout, b"one ");
    output.push(Stdout, b"two ");
    output.push(Stderr, b"error");
    let first = output.read(start, true, false).unwrap();
    assert_eq!(
        chunks(&first),
        [(Stdout, "one two ".into()), (Stderr, "error".into())]
    );

    output.push(Stderr, b"!");
    output.push(Stdout, b"three");
    let cursor = OutputCursor::parse(&first.next.to_string()).unwrap();
    let second = output.read(cursor, true, false).unwrap();
    assert_eq!(
        chunks(&second),
        [(Stderr, "!".into()), (Stdout, "three".into())]
    );
    assert!(chunks(&output.read(second.next, true, true).unwrap()).is_empty());
    // The same position can be read again.
    let again = output.read(cursor, true, false).unwrap();
    assert_eq!(chunks(&again), chunks(&second));
    assert_eq!(again.next, second.next);
}

#[test]
fn oldest_output_is_dropped_and_counted() {
    let output = LiveOutput::new(100);
    let mut written = Vec::new();
    for number in 0..1000 {
        let line = format!("{number}\n");
        output.push(Stdout, line.as_bytes());
        written.extend(line.into_bytes());
    }
    let read = output.read(OutputCursor::default(), true, true).unwrap();
    let kept = &read.chunks[0].1;
    assert_eq!(kept.len(), 100 - PART_COST);
    assert!(written.ends_with(kept));
    assert_eq!(read.dropped_bytes as usize + kept.len(), written.len());
    // Only what is behind the cursor counts.
    let cursor = OutputCursor([read.dropped_bytes - 7, 0]);
    let read = output.read(cursor, true, true).unwrap();
    assert_eq!(read.dropped_bytes, 7);
    assert_eq!(output.read(read.next, true, true).unwrap().dropped_bytes, 0);
}

#[test]
fn memory_is_limited_when_the_streams_take_turns() {
    let output = LiveOutput::new(10_000);
    let capacity = output.buffer().bytes.capacity();
    for _ in 0..100_000 {
        output.push(Stdout, b"a");
        output.push(Stderr, b"b");
    }
    let buffer = output.buffer();
    assert_eq!(buffer.bytes.capacity(), capacity);
    assert!(capacity <= 10_000 + 2 * crate::exec::OUTPUT_READ_BUFFER_SIZE);
    assert!(buffer.parts.capacity() * size_of::<Part>() <= 2 * 10_000);
    assert_eq!(buffer.dropped, [100_000 - 294; 2]);
}

#[test]
fn characters_are_never_split() {
    let text = "汉é😀x".repeat(3);
    for size in 1..8 {
        let output = LiveOutput::new(1000);
        let mut cursor = OutputCursor::default();
        let mut stdout = String::new();
        for bytes in text.as_bytes().chunks(size) {
            output.push(Stdout, bytes);
            output.push(Stderr, b"-");
            let read = output.read(cursor, true, false).unwrap();
            for (stream, chunk) in chunks(&read) {
                match stream {
                    Stdout => stdout.push_str(&chunk),
                    Stderr => assert_eq!(chunk, "-"),
                }
            }
            cursor = read.next;
        }
        assert_eq!(stdout, text, "{size}");
        let all = output.read(OutputCursor::default(), true, false).unwrap();
        assert!(
            chunks(&all)
                .iter()
                .all(|(_, chunk)| !chunk.contains('\u{fffd}'))
        );
    }
}

#[test]
fn what_is_cut_off_comes_with_the_next_read() {
    let output = LiveOutput::new(1000);
    let parts = [(Stdout, "a汉é"), (Stderr, "error 😀"), (Stdout, "end")];
    for (stream, text) in parts {
        output.push(stream, text.as_bytes());
    }
    for limit in 1..30 {
        let mut cursor = OutputCursor::default();
        let mut texts = [String::new(), String::new()];
        let mut has_more = true;
        while has_more {
            let mut read = output.read(cursor, true, true).unwrap();
            has_more = read.truncate(limit);
            let mut len = 0;
            for (stream, chunk) in chunks(&read) {
                len += chunk.len();
                // The chunks keep their order, so the first one is complete before the second.
                texts[stream as usize].push_str(&chunk);
                assert!(stream == Stdout || texts[0].starts_with("a汉é"), "{limit}");
            }
            // A character has at most 4 bytes.
            assert!((1..=limit.max(4)).contains(&len), "{limit}: {len}");
            cursor = read.next;
        }
        assert_eq!(texts, ["a汉éend", "error 😀"], "{limit}");
    }
}

#[test]
fn first_bytes_of_a_character_wait_for_the_others_only_in_text() {
    let output = LiveOutput::new(1000);
    let start = OutputCursor::default();
    output.push(Stdout, "a汉".as_bytes().split_at(3).0);
    let read = output.read(start, true, false).unwrap();
    assert_eq!(chunks(&read), [(Stdout, "a".into())]);
    assert!(
        output
            .read(read.next, true, false)
            .unwrap()
            .chunks
            .is_empty()
    );

    let bytes = output.read(start, false, false).unwrap();
    assert_eq!(bytes.chunks, [(Stdout, b"a\xe6\xb1".to_vec())]);
    let end = output.read(read.next, true, true).unwrap();
    assert_eq!(chunks(&end), [(Stdout, "\u{fffd}".into())]);
}

#[test]
fn half_a_character_after_dropped_output_is_dropped_too() {
    let output = LiveOutput::new(100);
    output.push(Stdout, "汉".repeat(50).as_bytes());
    let read = output.read(OutputCursor::default(), true, true).unwrap();
    let text = &chunks(&read)[0].1;
    assert_eq!(*text, "汉".repeat(28));
    assert_eq!(read.dropped_bytes, 150 - 84);
}

#[test]
fn cursors_are_checked() {
    let output = LiveOutput::new(1000);
    output.push(Stdout, b"text");
    for (cursor, valid) in [("0", true), ("4.0", true), ("5.0", false), ("0.1", false)] {
        let cursor = OutputCursor::parse(cursor).unwrap();
        assert_eq!(output.read(cursor, true, true).is_some(), valid);
    }
    for cursor in ["", "x", "-1", "1.", "1.2.3"] {
        assert!(OutputCursor::parse(cursor).is_none(), "{cursor}");
    }
}
