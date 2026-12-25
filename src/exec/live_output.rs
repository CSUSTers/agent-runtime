use super::characters::{without_partial_end, without_partial_start};
use serde::Serialize;
use std::{
    collections::VecDeque,
    fmt,
    sync::{Mutex, MutexGuard, PoisonError},
};
use tokio::sync::watch;

/// What the management of one part costs in memory.
const PART_COST: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

const STREAMS: [OutputStream; 2] = [OutputStream::Stdout, OutputStream::Stderr];

/// The number of bytes before the position, for each stream.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OutputCursor([u64; 2]);

impl OutputCursor {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (stdout, stderr) = text.split_once('.').unwrap_or((text, "0"));
        Some(Self([stdout.parse().ok()?, stderr.parse().ok()?]))
    }
}

impl fmt::Display for OutputCursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}.{}", self.0[0], self.0[1])
    }
}

/// The output of a command that somebody reads while it runs. When the limit is reached, the
/// oldest bytes are dropped, so the command never waits for a reader.
pub struct LiveOutput {
    limit: usize,
    buffer: Mutex<Buffer>,
    changed: watch::Sender<()>,
}

struct Buffer {
    /// Both streams, in the order in which they were read.
    bytes: VecDeque<u8>,
    /// Which stream the bytes belong to.
    parts: VecDeque<Part>,
    /// How many bytes of each stream were dropped.
    dropped: [u64; 2],
}

struct Part {
    stream: OutputStream,
    len: usize,
}

pub(crate) struct NewOutput {
    pub(crate) chunks: Vec<(OutputStream, Vec<u8>)>,
    pub(crate) next: OutputCursor,
    /// Bytes behind the cursor that are not available any more.
    pub(crate) dropped_bytes: u64,
}

impl NewOutput {
    /// Leaves everything behind the first `limit` bytes for the next read. Returns whether there is
    /// something.
    pub(crate) fn truncate(&mut self, limit: usize) -> bool {
        // Any character fits. Otherwise the next read would start at the same one again, forever.
        let mut room = limit.max(4);
        let mut is_cut = false;
        self.chunks.retain_mut(|(stream, bytes)| {
            if bytes.len() <= room {
                room -= bytes.len();
                return true;
            }
            is_cut = true;
            let kept = without_partial_end(&bytes[..room]).len();
            room = 0;
            self.next.0[*stream as usize] -= (bytes.len() - kept) as u64;
            bytes.truncate(kept);
            kept > 0
        });
        is_cut
    }
}

impl LiveOutput {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit,
            buffer: Mutex::new(Buffer {
                // Otherwise it would grow to twice the limit. Unused pages need no memory.
                bytes: VecDeque::with_capacity(limit + super::OUTPUT_READ_BUFFER_SIZE),
                parts: VecDeque::new(),
                dropped: [0; 2],
            }),
            changed: watch::Sender::new(()),
        }
    }

    fn buffer(&self) -> MutexGuard<'_, Buffer> {
        self.buffer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Tells when there may be something new.
    pub(crate) fn subscribe(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }

    pub(crate) fn wake_readers(&self) {
        self.changed.send_replace(());
    }

    pub(crate) fn has_dropped_bytes(&self) -> bool {
        self.buffer().dropped != [0; 2]
    }

    pub(super) fn push(&self, stream: OutputStream, bytes: &[u8]) {
        self.buffer().push(stream, bytes, self.limit);
        self.wake_readers();
    }

    /// All of it as text.
    pub(super) fn text(&self) -> String {
        let output = self.read(OutputCursor::default(), true, true);
        let chunks = output.map(|output| output.chunks).unwrap_or_default();
        chunks
            .iter()
            .map(|(_, bytes)| String::from_utf8_lossy(bytes))
            .collect()
    }

    /// `None` if the cursor is behind the end of the output.
    ///
    /// With `whole_characters`, no character is split between two chunks of a stream. Its first
    /// bytes at the end of the output are left for the next call, unless the output is `complete`.
    pub(crate) fn read(
        &self,
        cursor: OutputCursor,
        whole_characters: bool,
        complete: bool,
    ) -> Option<NewOutput> {
        let buffer = self.buffer();
        let mut position = 0;
        // Of the current part, for each stream.
        let mut offset = buffer.dropped;
        let mut dropped = [0, 1].map(|stream| offset[stream].saturating_sub(cursor.0[stream]));
        let mut unfinished = [Vec::new(), Vec::new()];
        // Whether the next byte can be in the middle of a character.
        let mut is_cut = dropped.map(|dropped| dropped > 0);
        let mut chunks = Vec::new();
        for part in &buffer.parts {
            let stream = part.stream as usize;
            let known = cursor.0[stream]
                .saturating_sub(offset[stream])
                .min(part.len as u64) as usize;
            let mut bytes = std::mem::take(&mut unfinished[stream]);
            bytes.extend(buffer.bytes.range(position + known..position + part.len));
            position += part.len;
            offset[stream] += part.len as u64;
            if whole_characters {
                if is_cut[stream] {
                    let rest = without_partial_start(&bytes).len();
                    dropped[stream] += (bytes.len() - rest) as u64;
                    bytes.drain(..bytes.len() - rest);
                    is_cut[stream] = bytes.is_empty();
                }
                unfinished[stream] = bytes.split_off(without_partial_end(&bytes).len());
            }
            if !bytes.is_empty() {
                chunks.push((part.stream, bytes));
            }
        }
        if (0..2).any(|stream| cursor.0[stream] > offset[stream]) {
            return None;
        }
        for (stream, bytes) in STREAMS.into_iter().zip(unfinished) {
            if complete && !bytes.is_empty() {
                chunks.push((stream, bytes));
            } else {
                offset[stream as usize] -= bytes.len() as u64;
            }
        }
        Some(NewOutput {
            chunks,
            next: OutputCursor(offset),
            dropped_bytes: dropped.iter().sum(),
        })
    }
}

impl Buffer {
    fn push(&mut self, stream: OutputStream, bytes: &[u8], limit: usize) {
        self.bytes.extend(bytes);
        match self.parts.back_mut() {
            Some(part) if part.stream == stream => part.len += bytes.len(),
            _ => self.parts.push_back(Part {
                stream,
                len: bytes.len(),
            }),
        }
        loop {
            // Counted, because a command can switch between the streams after every byte.
            let used = self.bytes.len() + self.parts.len() * PART_COST;
            let excess = used.saturating_sub(limit);
            let Some(oldest) = self.parts.front_mut().filter(|_| excess > 0) else {
                break;
            };
            let count = excess.min(oldest.len);
            oldest.len -= count;
            self.bytes.drain(..count);
            self.dropped[oldest.stream as usize] += count as u64;
            if oldest.len == 0 {
                self.parts.pop_front();
            }
        }
    }
}

#[cfg(test)]
mod tests;
