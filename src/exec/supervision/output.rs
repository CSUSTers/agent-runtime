use super::super::*;
use std::collections::VecDeque;

/// Below this limit there is no room for a marker and two useful parts, so only the start is kept.
const MIN_LIMIT_FOR_TAIL: usize = 64;

#[derive(Default)]
pub(in crate::exec) struct CollectedOutput {
    pub(super) text: String,
    /// Bytes that the command wrote and that are missing in `text`.
    pub(super) dropped_bytes: u64,
}

/// Reads everything, because a command blocks when nobody empties its pipe, but keeps only the
/// start and the end: at most `limit` bytes with the marker between them.
pub(super) async fn collect_output<R>(mut reader: R, limit: usize) -> io::Result<CollectedOutput>
where
    R: AsyncRead + Unpin,
{
    let tail_limit = if limit < MIN_LIMIT_FOR_TAIL {
        0
    } else {
        limit / 2
    };
    let head_limit = limit - tail_limit;
    let mut head = Vec::with_capacity(head_limit.min(OUTPUT_READ_BUFFER_SIZE));
    let mut tail = VecDeque::<u8>::new();
    let mut total = 0_u64;
    let mut buffer = [0_u8; OUTPUT_READ_BUFFER_SIZE];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        total += read as u64;
        let (first, rest) = buffer[..read].split_at(read.min(head_limit - head.len()));
        head.extend_from_slice(first);
        let rest = &rest[rest.len().saturating_sub(tail_limit)..];
        tail.drain(..(tail.len() + rest.len()).saturating_sub(tail_limit));
        tail.extend(rest);
    }
    head.extend(tail);
    let output = Output {
        head_len: head_limit.min(head.len()),
        total,
        kept: head,
    };
    Ok(output.into_text(limit))
}

struct Output {
    /// The start and the end. Together they are everything if they are `total` bytes long.
    kept: Vec<u8>,
    head_len: usize,
    total: u64,
}

impl Output {
    fn into_text(self, limit: usize) -> CollectedOutput {
        let complete = self.kept.len() as u64 == self.total;
        if complete {
            let text = String::from_utf8_lossy(&self.kept);
            // Every invalid byte becomes a character of three bytes.
            if text.len() <= limit {
                return CollectedOutput {
                    text: text.into_owned(),
                    dropped_bytes: 0,
                };
            }
        }
        let (head, tail) = if complete {
            (&self.kept[..], &self.kept[..])
        } else {
            let (head, tail) = self.kept.split_at(self.head_len);
            (without_partial_end(head), without_partial_start(tail))
        };
        if limit < MIN_LIMIT_FOR_TAIL {
            let (text, used) = start_of(head, limit);
            return CollectedOutput {
                text,
                dropped_bytes: self.total - used,
            };
        }
        // The marker contains the number of dropped bytes, which depends on the length of the
        // marker.
        let mut digits = 1;
        loop {
            let room = limit - marker(0).len() + 1 - digits;
            let (mut text, head_used) = start_of(head, room / 2);
            let rest = if complete {
                &tail[head_used as usize..]
            } else {
                tail
            };
            let (end, tail_used) = end_of(rest, room - text.len());
            let dropped_bytes = self.total - head_used - tail_used;
            let marker = marker(dropped_bytes);
            if text.len() + marker.len() + end.len() <= limit {
                text.push_str(&marker);
                text.push_str(&end);
                return CollectedOutput {
                    text,
                    dropped_bytes,
                };
            }
            digits += 1;
        }
    }
}

fn marker(dropped_bytes: u64) -> String {
    format!("\n[truncated: {dropped_bytes} bytes dropped]\n")
}

/// The characters of `bytes` with the number of bytes that each one stands for.
fn characters(bytes: &[u8]) -> impl Iterator<Item = (char, u64)> {
    bytes.utf8_chunks().flat_map(|chunk| {
        let invalid = chunk.invalid().len() as u64;
        chunk
            .valid()
            .chars()
            .map(|char| (char, char.len_utf8() as u64))
            .chain((invalid > 0).then_some((char::REPLACEMENT_CHARACTER, invalid)))
    })
}

/// As many characters from the start as fit into `room`, and the number of bytes that they stand
/// for.
fn start_of(bytes: &[u8], room: usize) -> (String, u64) {
    let mut text = String::new();
    let mut used = 0;
    for (char, len) in characters(bytes) {
        if text.len() + char.len_utf8() > room {
            break;
        }
        text.push(char);
        used += len;
    }
    (text, used)
}

/// The same from the end.
fn end_of(bytes: &[u8], room: usize) -> (String, u64) {
    let mut length = characters(bytes)
        .map(|(char, _)| char.len_utf8())
        .sum::<usize>();
    let mut text = String::new();
    let mut used = 0;
    for (char, len) in characters(bytes) {
        if length <= room {
            text.push(char);
            used += len;
        }
        length -= char.len_utf8();
    }
    (text, used)
}

/// Removes a character that continues behind the end.
fn without_partial_end(bytes: &[u8]) -> &[u8] {
    for (index, byte) in bytes.iter().enumerate().rev().take(3) {
        match byte {
            0x80..=0xbf => {}
            0xc0..=0xff => {
                let length = byte.leading_ones() as usize;
                return if index + length > bytes.len() {
                    &bytes[..index]
                } else {
                    bytes
                };
            }
            _ => break,
        }
    }
    bytes
}

/// Removes the rest of a character that began before the start.
fn without_partial_start(bytes: &[u8]) -> &[u8] {
    let rest = bytes
        .iter()
        .take(3)
        .take_while(|byte| matches!(byte, 0x80..=0xbf))
        .count();
    &bytes[rest..]
}
pub(super) async fn join_collector(
    task: JoinHandle<io::Result<CollectedOutput>>,
    stream: &str,
) -> Result<CollectedOutput, SupervisorError> {
    task.await
        .map_err(|error| SupervisorError::Command(format!("{stream} collector failed: {error}")))?
        .map_err(|error| SupervisorError::Command(format!("{stream} collection failed: {error}")))
}

pub(super) async fn join_collector_bounded(
    mut task: JoinHandle<io::Result<CollectedOutput>>,
    stream: &str,
) -> Result<CollectedOutput, SupervisorError> {
    match tokio::time::timeout(Duration::from_secs(1), &mut task).await {
        Ok(result) => result
            .map_err(|error| {
                SupervisorError::Command(format!("{stream} collector failed: {error}"))
            })?
            .map_err(|error| {
                SupervisorError::Command(format!("{stream} collection failed: {error}"))
            }),
        Err(_) => {
            task.abort();
            Err(SupervisorError::Command(format!(
                "{stream} collector did not finish during cleanup"
            )))
        }
    }
}

#[cfg(test)]
mod tests;
