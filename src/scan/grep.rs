use super::{BoundedText, READ_CHUNK_BYTES, TRUNCATION_MARKER};
use crate::workspace_fs::is_symlink_loop;
use regex::bytes::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub const GREP_MAX_SCANNED_BYTES: usize = 32 * 1024 * 1024;
pub const GREP_MAX_ENTRIES: usize = 10_000;
pub const GREP_MAX_ELAPSED: Duration = Duration::from_secs(2);
pub const GREP_MAX_LINE_BYTES: usize = 64 * 1024;
pub const GREP_MAX_DEPTH: usize = 128;
/// How much of a matching line is returned.
pub const GREP_MAX_SHOWN_BYTES: usize = 1000;
const SHOWN_BYTES_BEFORE_MATCH: usize = 200;

/// Why a search did not look at everything. Only the first three let it continue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchLimit {
    LongLine,
    Depth,
    Unreadable,
    Entries,
    Bytes,
    Time,
    Output,
}

impl SearchLimit {
    fn explanation(self) -> &'static str {
        match self {
            Self::LongLine => "only the first 64 KiB of some lines were searched",
            Self::Depth => "directories deeper than 128 levels were skipped",
            Self::Unreadable => "some files or directories could not be read",
            Self::Entries => "stopped after 10000 files and directories",
            Self::Bytes => "stopped after 32 MiB",
            Self::Time => "stopped after 2 seconds",
            Self::Output => "stopped because the output is full",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ScanLimits {
    pub max_scanned_bytes: usize,
    pub max_entries: usize,
    pub max_elapsed: Duration,
}

impl ScanLimits {
    pub const fn grep() -> Self {
        Self {
            max_scanned_bytes: GREP_MAX_SCANNED_BYTES,
            max_entries: GREP_MAX_ENTRIES,
            max_elapsed: GREP_MAX_ELAPSED,
        }
    }

    /// For reading lines. The 32 MiB of a search would exclude just the log files whose end is of
    /// interest.
    pub const fn lines() -> Self {
        Self {
            max_scanned_bytes: 1 << 30,
            ..Self::grep()
        }
    }

    /// Only the depth is still limited.
    pub const fn unlimited() -> Self {
        Self {
            max_scanned_bytes: usize::MAX,
            max_entries: usize::MAX,
            max_elapsed: Duration::MAX,
        }
    }
}

pub struct ScanBudget {
    limits: ScanLimits,
    started: Instant,
    cancel: Arc<AtomicBool>,
    scanned_bytes: usize,
    entries: usize,
    stopped: bool,
    limits_hit: BTreeSet<SearchLimit>,
    /// Number of files and directories that could not be read.
    unreadable: usize,
    /// The first of them, with the reason.
    first_unreadable: Option<(PathBuf, String)>,
}

impl ScanBudget {
    pub fn new(limits: ScanLimits, cancel: Arc<AtomicBool>) -> Self {
        Self {
            limits,
            started: Instant::now(),
            cancel,
            scanned_bytes: 0,
            entries: 0,
            stopped: false,
            limits_hit: BTreeSet::new(),
            unreadable: 0,
            first_unreadable: None,
        }
    }

    pub fn enter_entry(&mut self) -> bool {
        if !self.check_control() {
            return false;
        }
        self.entries = self.entries.saturating_add(1);
        if self.entries > self.limits.max_entries {
            self.stop(SearchLimit::Entries);
            return false;
        }
        true
    }

    pub fn read_chunk<R: Read>(
        &mut self,
        reader: &mut R,
        buffer: &mut [u8],
    ) -> io::Result<Option<usize>> {
        if !self.check_control() {
            return Ok(None);
        }
        if self.scanned_bytes >= self.limits.max_scanned_bytes {
            self.stop(SearchLimit::Bytes);
            return Ok(None);
        }
        let remaining = self.limits.max_scanned_bytes - self.scanned_bytes;
        let read_len = buffer.len().min(remaining);
        let read = reader.read(&mut buffer[..read_len])?;
        if read == 0 {
            return Ok(Some(0));
        }
        self.scanned_bytes += read;
        if !self.check_control() {
            return Ok(None);
        }
        Ok(Some(read))
    }

    /// The search must end. Every function that can cause this sets it itself.
    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Everything that makes the result incomplete.
    pub fn limits_hit(&self) -> &BTreeSet<SearchLimit> {
        &self.limits_hit
    }

    /// Something was skipped, but the search goes on.
    pub fn skipped(&mut self, limit: SearchLimit) {
        self.limits_hit.insert(limit);
    }

    /// Remembers that something could not be read, unless a command has removed it or has put
    /// something else in its place.
    pub(crate) fn unreadable(&mut self, path: &Path, error: &io::Error) {
        if matches!(
            error.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::IsADirectory
        ) || is_symlink_loop(error)
        {
            return;
        }
        self.skipped(SearchLimit::Unreadable);
        self.unreadable += 1;
        self.first_unreadable
            .get_or_insert_with(|| (path.to_path_buf(), error.to_string()));
    }

    /// Writes a warning if the scan has not reached everything. Returns whether this is the case.
    pub(crate) fn warn_if_incomplete(&self, namespace_hash: &str, message: &str) -> bool {
        let first = self.first_unreadable.as_ref();
        let too_deep = self.limits_hit.contains(&SearchLimit::Depth);
        let is_incomplete = first.is_some() || too_deep;
        if is_incomplete {
            tracing::warn!(
                namespace_hash,
                too_deep,
                unreadable = self.unreadable,
                path = first.map(|(path, _)| tracing::field::display(path.display())),
                error = first.map(|(_, error)| error.as_str()),
                "{message}"
            );
        }
        is_incomplete
    }

    pub(crate) fn stop(&mut self, limit: SearchLimit) {
        self.stopped = true;
        self.limits_hit.insert(limit);
    }

    pub fn check(&mut self) -> bool {
        self.check_control()
    }

    fn check_control(&mut self) -> bool {
        if self.cancel.load(Ordering::Acquire) {
            self.stopped = true;
        } else if self.started.elapsed() >= self.limits.max_elapsed {
            self.stop(SearchLimit::Time);
        }
        !self.stopped
    }
}

/// Appends the matching lines to `output`, as far as `budget` allows.
pub fn grep_reader_bounded<R: Read>(
    reader: &mut R,
    display_path: &str,
    pattern: &Regex,
    budget: &mut ScanBudget,
    output: &mut String,
    output_limit: usize,
) -> io::Result<()> {
    let mut buffer = [0_u8; READ_CHUNK_BYTES];
    let mut line = Vec::new();
    let mut line_number = 1_usize;

    while let Some(read) = budget.read_chunk(reader, &mut buffer)? {
        if read == 0 {
            if !line.is_empty()
                && !grep_line(
                    display_path,
                    line_number,
                    &line,
                    pattern,
                    output,
                    output_limit,
                )
            {
                budget.stop(SearchLimit::Output);
            }
            break;
        }
        for byte in &buffer[..read] {
            if *byte == b'\n' {
                if !grep_line(
                    display_path,
                    line_number,
                    &line,
                    pattern,
                    output,
                    output_limit,
                ) {
                    budget.stop(SearchLimit::Output);
                    return Ok(());
                }
                line.clear();
                line_number += 1;
            } else if line.len() < GREP_MAX_LINE_BYTES {
                line.push(*byte);
            } else {
                budget.skipped(SearchLimit::LongLine);
            }
        }
    }
    Ok(())
}

/// Returns false when the output is full.
fn grep_line(
    display_path: &str,
    line_number: usize,
    line: &[u8],
    pattern: &Regex,
    output: &mut String,
    output_limit: usize,
) -> bool {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let Some(found) = pattern.find(line) else {
        return true;
    };
    let shown = if line.contains(&0) {
        "[binary data]".to_string()
    } else {
        shown_part(line, found.start())
    };
    push_bounded(
        output,
        &format!("{display_path}:{line_number}:{shown}\n"),
        output_limit,
    )
}

/// The part of a line around the match, without splitting a character. Bytes that are not UTF-8
/// become `U+FFFD`.
fn shown_part(line: &[u8], match_start: usize) -> String {
    if line.len() <= GREP_MAX_SHOWN_BYTES {
        return String::from_utf8_lossy(line).into_owned();
    }
    let is_boundary = |index: usize| line.get(index).is_none_or(|byte| byte & 0xc0 != 0x80);
    // A character has at most 4 bytes. In other data every position is as good as the next one.
    let boundary = |index: usize| {
        (index..=index + 3)
            .find(|index| is_boundary(*index))
            .unwrap_or(index)
    };
    let start = match_start
        .saturating_sub(SHOWN_BYTES_BEFORE_MATCH)
        .min(line.len() - GREP_MAX_SHOWN_BYTES);
    let start = if start == 0 { 0 } else { boundary(start) };
    let end = boundary(start + GREP_MAX_SHOWN_BYTES).min(line.len());
    format!(
        "{}{}{}",
        if start > 0 { "..." } else { "" },
        String::from_utf8_lossy(&line[start..end]),
        if end < line.len() { "..." } else { "" },
    )
}

fn push_bounded(output: &mut String, value: &str, output_limit: usize) -> bool {
    let remaining = output_limit.saturating_sub(output.len());
    output.push_str(&value[..value.floor_char_boundary(remaining)]);
    value.len() <= remaining
}

/// Adds the reasons for an incomplete result to the end of the output. Together they are not
/// longer than `output_limit`: a client that cuts the text itself would lose the reasons.
pub fn finish_grep_output(
    mut output: String,
    budget: &mut ScanBudget,
    output_limit: usize,
) -> BoundedText {
    if budget.limits_hit.is_empty() {
        return BoundedText {
            text: output,
            truncated: false,
        };
    }
    let mut note = grep_note(&budget.limits_hit);
    if output.len() + note.len() > output_limit {
        budget.stop(SearchLimit::Output);
        note = grep_note(&budget.limits_hit);
        if note.len() > output_limit / 2 {
            note = TRUNCATION_MARKER.to_string();
        }
        output.truncate(output.floor_char_boundary(output_limit.saturating_sub(note.len())));
    }
    output.push_str(&note);
    BoundedText {
        text: output,
        truncated: true,
    }
}

fn grep_note(limits: &BTreeSet<SearchLimit>) -> String {
    let reasons = limits
        .iter()
        .map(|limit| limit.explanation())
        .collect::<Vec<_>>()
        .join("; ");
    format!("\n[search incomplete: {reasons}]{TRUNCATION_MARKER}")
}
