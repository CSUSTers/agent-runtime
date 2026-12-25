use super::*;
use tokio::io::AsyncWriteExt as _;

#[tokio::test(start_paused = true)]
async fn output_ends_with_the_command_whatever_the_pipe_does() {
    let ended = CancellationToken::new();
    let (mut pipe, silent) = tokio::io::duplex(100);
    let silent = tokio::spawn(collect_ends(silent, 100, ended.clone()));
    let endless = tokio::spawn(collect_ends(tokio::io::repeat(b'x'), 100, ended.clone()));
    pipe.write_all(b"text").await.unwrap();
    ended.cancel();
    // The clock stands still while something is read.
    for _ in 0..100 {
        tokio::time::advance(REST_TIMEOUT).await;
    }

    assert!(silent.is_finished() && endless.is_finished());
    assert_eq!(silent.await.unwrap().unwrap().text, "text");
}

async fn collect(bytes: &[u8], limit: usize) -> CollectedOutput {
    let output = collect_ends(bytes, limit, CancellationToken::new())
        .await
        .unwrap();
    assert!(output.text.len() <= limit, "{} bytes", output.text.len());
    output
}

#[tokio::test]
async fn long_output_keeps_the_start_and_the_end() {
    let mut build = (1..=1000)
        .map(|unit| format!("compiling unit {unit}\n"))
        .collect::<String>();
    build.push_str("error: undefined symbol foo\n");
    assert_eq!(build.len(), 18_921);

    let output = collect(build.as_bytes(), 12_000).await;

    assert_eq!(output.dropped_bytes, 6954);
    assert_eq!(output.text.len(), 12_000);
    let (start, end) = output
        .text
        .split_once("\n[truncated: 6954 bytes dropped]\n")
        .unwrap();
    assert!(build.starts_with(start) && start.len() > 5900);
    assert!(build.ends_with(end) && end.len() > 5900);
}

#[tokio::test]
async fn output_is_complete_up_to_the_limit() {
    let bytes = [b'x'; 12_001];
    let output = collect(&bytes[1..], 12_000).await;
    assert_eq!((output.text.len(), output.dropped_bytes), (12_000, 0));
    let output = collect(&bytes, 12_000).await;
    assert_eq!(output.dropped_bytes, 12_001 - (12_000 - 31));
}

#[tokio::test]
async fn cuts_do_not_split_characters() {
    // Every offset of the cuts within a character.
    for start in 0..4 {
        for char in ["é", "汉", "😀"] {
            let text = "x".repeat(start) + &char.repeat(500);
            let output = collect(text.as_bytes(), 200).await;
            assert!(!output.text.contains('\u{FFFD}'), "{}", output.text);
            assert!(output.text.starts_with(&text[..start + char.len()]));
            assert!(output.text.ends_with(char));
            let marker = format!("\n[truncated: {} bytes dropped]\n", output.dropped_bytes);
            assert!(output.text.contains(&marker), "{}", output.text);
            let kept = output.text.len() - marker.len();
            assert_eq!(kept as u64 + output.dropped_bytes, text.len() as u64);
        }
    }
}

#[tokio::test]
async fn invalid_bytes_are_replaced_within_the_limit() {
    let output = collect(&[0xff; 60], 200).await;
    assert_eq!(output.text, "\u{FFFD}".repeat(60));
    assert_eq!(output.dropped_bytes, 0);
    // It fits before the replacement, but not afterwards.
    for length in [100, 200, 5000] {
        let output = collect(&vec![0xff; length], 200).await;
        let kept = output.text.matches('\u{FFFD}').count() as u64;
        assert!(kept > 40);
        assert_eq!(kept + output.dropped_bytes, length as u64);
    }
}

#[tokio::test]
async fn small_limit_keeps_only_the_start() {
    for limit in [1, 2, 63] {
        let output = collect("汉".repeat(50).as_bytes(), limit).await;
        assert_eq!(output.text, "汉".repeat(limit / 3));
        assert_eq!(output.dropped_bytes, 150 - output.text.len() as u64);
    }
    collect(&[b'x'; 65], 64).await;
}

#[tokio::test]
async fn endless_output_is_read_to_the_end() {
    let endless = tokio::io::repeat(b'x').take(100 * 1024 * 1024);
    let output = collect_ends(endless, 1000, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(output.text.len(), 1000);
    assert_eq!(output.dropped_bytes, 100 * 1024 * 1024 - (1000 - 38));
}
