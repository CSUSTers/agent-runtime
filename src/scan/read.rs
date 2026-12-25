use super::ScanBudget;
use std::{
    io::{self, BufRead as _, BufReader, Read, Seek},
    sync::atomic::{AtomicBool, Ordering},
};

pub const READ_CHUNK_BYTES: usize = 8 * 1024;
pub const TRUNCATION_MARKER: &str = "\n[truncated]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedText {
    pub text: String,
    pub truncated: bool,
}

pub fn read_text_bounded_cancellable<R: Read>(
    reader: &mut R,
    output_limit: usize,
    cancel: &AtomicBool,
) -> io::Result<BoundedText> {
    let retained_limit = output_limit.saturating_add(4);
    let mut bytes = Vec::with_capacity(retained_limit.min(READ_CHUNK_BYTES));
    let mut buffer = [0_u8; READ_CHUNK_BYTES];
    let mut valid_prefix = 0_usize;

    loop {
        valid_prefix += valid_prefix_len(&bytes[valid_prefix..])?;
        if cancel.load(Ordering::Acquire) {
            return Ok(truncated_prefix(&bytes, valid_prefix, output_limit));
        }
        if bytes.len() > output_limit && valid_prefix >= output_limit {
            return Ok(truncated_prefix(&bytes, valid_prefix, output_limit));
        }
        if bytes.len() == retained_limit {
            return Ok(truncated_prefix(&bytes, valid_prefix, output_limit));
        }

        let remaining = retained_limit - bytes.len();
        let read_len = buffer.len().min(remaining);
        let read = reader.read(&mut buffer[..read_len])?;
        if read == 0 {
            if valid_prefix != bytes.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "input is not valid UTF-8",
                ));
            }
            let text = String::from_utf8(bytes).expect("validated UTF-8 must convert");
            return Ok(if text.len() > output_limit {
                truncated_prefix(text.as_bytes(), text.len(), output_limit)
            } else {
                BoundedText {
                    text,
                    truncated: false,
                }
            });
        }
        bytes.extend_from_slice(&buffer[..read]);
    }
}

fn valid_prefix_len(bytes: &[u8]) -> io::Result<usize> {
    match std::str::from_utf8(bytes) {
        Ok(_) => Ok(bytes.len()),
        Err(error) if error.error_len().is_none() => Ok(error.valid_up_to()),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input is not valid UTF-8",
        )),
    }
}

fn truncated_prefix(bytes: &[u8], valid_prefix: usize, output_limit: usize) -> BoundedText {
    let valid = std::str::from_utf8(&bytes[..valid_prefix]).expect("validated UTF-8 must decode");
    let mut end = valid.len().min(output_limit);
    while !valid.is_char_boundary(end) {
        end -= 1;
    }
    BoundedText {
        text: format!("{}{TRUNCATION_MARKER}", &valid[..end]),
        truncated: true,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Lines {
    pub text: String,
    /// Counted from 1.
    pub start_line: u64,
    /// Where to go on. `None` at the end of the file.
    pub next_line: Option<u64>,
    /// `text` is only the beginning of one line.
    pub line_truncated: bool,
}

/// Fails with `ErrorKind::TimedOut` when the budget is used up.
struct BudgetedReader<'a, R> {
    reader: &'a mut R,
    budget: &'a mut ScanBudget,
}

impl<R: Read> Read for BudgetedReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.budget
            .read_chunk(self.reader, buffer)?
            .ok_or_else(|| io::ErrorKind::TimedOut.into())
    }
}

/// Reads complete lines with their line breaks. A negative `start_line` counts from the end: -1 is
/// the last line. `text` has at most `output_limit` bytes.
pub fn read_lines(
    reader: &mut (impl Read + Seek),
    start_line: i64,
    max_lines: u64,
    output_limit: usize,
    budget: &mut ScanBudget,
) -> io::Result<Lines> {
    let start_line = match u64::try_from(start_line) {
        Ok(start_line) => start_line,
        Err(_) => {
            let mut reader = BufReader::new(BudgetedReader { reader, budget });
            let mut lines = 0_u64;
            while reader.skip_until(b'\n')? > 0 {
                lines += 1;
            }
            (lines + 1).saturating_sub(start_line.unsigned_abs()).max(1)
        }
    };
    reader.rewind()?;
    let mut reader = BufReader::new(BudgetedReader { reader, budget });
    for _ in 1..start_line {
        if reader.skip_until(b'\n')? == 0 {
            break;
        }
    }

    let mut text = Vec::new();
    let mut next_line = start_line;
    let mut line_truncated = false;
    while next_line - start_line < max_lines {
        let complete = text.len();
        // One byte more than there is room for shows that a line is too long.
        let room = output_limit - complete;
        let read = (&mut reader)
            .take(room as u64 + 1)
            .read_until(b'\n', &mut text)?;
        if read == 0 {
            break;
        }
        if read > room {
            if complete > 0 {
                text.truncate(complete);
                return into_lines(text, start_line, Some(next_line), false);
            }
            line_truncated = true;
            if !text.ends_with(b"\n") {
                reader.skip_until(b'\n')?;
            }
            text.truncate(output_limit);
            let valid = valid_prefix_len(&text)?;
            text.truncate(valid);
        }
        next_line += 1;
        if line_truncated {
            break;
        }
    }
    let is_end = reader.fill_buf()?.is_empty();
    into_lines(
        text,
        start_line,
        (!is_end).then_some(next_line),
        line_truncated,
    )
}

fn into_lines(
    text: Vec<u8>,
    start_line: u64,
    next_line: Option<u64>,
    line_truncated: bool,
) -> io::Result<Lines> {
    Ok(Lines {
        text: String::from_utf8(text)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "input is not valid UTF-8"))?,
        start_line,
        next_line,
        line_truncated,
    })
}
