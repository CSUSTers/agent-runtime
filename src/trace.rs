use crate::jsonl_file::JsonlFile;
use std::{
    fs::create_dir_all,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};
use tracing::warn;

#[derive(Clone)]
pub struct JsonlTraceSink {
    /// `None` when no trace is written.
    inner: Option<Arc<TraceSinkInner>>,
}

struct TraceSinkInner {
    state: Mutex<SinkState>,
    write_failures: AtomicU64,
}

struct SinkState {
    file: JsonlFile,
    /// Records that were lost since the last successful write.
    lost: u64,
}

impl JsonlTraceSink {
    /// When the file would exceed `max_bytes`, it becomes `<path>.1`, and at most `max_files` old
    /// files are kept. A `max_bytes` of 0 turns that off.
    pub fn new(path: PathBuf, max_bytes: u64, max_files: u32) -> Self {
        Self {
            inner: Some(Arc::new(TraceSinkInner {
                state: Mutex::new(SinkState {
                    file: JsonlFile::new(path, max_bytes, max_files, |error| {
                        warn!(%error, "trace file cannot be renamed; it grows beyond its limit");
                    }),
                    lost: 0,
                }),
                write_failures: AtomicU64::new(0),
            })),
        }
    }

    pub fn disabled() -> Self {
        Self { inner: None }
    }

    /// How many records were lost because they could not be written.
    pub fn write_failures(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |inner| inner.write_failures.load(Ordering::Relaxed))
    }

    /// Appends one record. The terminating newline is added here, so that concurrent records
    /// never share a line. A failure is also logged and counted here.
    pub async fn append_record(&self, mut record: Vec<u8>) -> io::Result<()> {
        let Some(inner) = self.inner.clone() else {
            return Ok(());
        };
        record.push(b'\n');
        tokio::task::spawn_blocking(move || inner.append(&record))
            .await
            .map_err(io::Error::other)?
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> PathBuf {
        let state = self.inner.as_ref().unwrap().state.lock().unwrap();
        state.file.path().to_path_buf()
    }
}

impl TraceSinkInner {
    fn append(&self, record: &[u8]) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let result = write(&mut state.file, record);
        match &result {
            Ok(()) if state.lost > 0 => {
                warn!(lost = state.lost, "trace records are written again");
                state.lost = 0;
            }
            Ok(()) => {}
            Err(error) => {
                if state.lost == 0 {
                    warn!(%error, "trace record cannot be written; further failures are not logged");
                }
                state.lost += 1;
                self.write_failures.fetch_add(1, Ordering::Relaxed);
            }
        }
        result
    }
}

fn write(file: &mut JsonlFile, record: &[u8]) -> io::Result<()> {
    match file.append(record) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        result => return result.map(drop),
    }
    if let Some(parent) = file.path().parent() {
        create_dir_all(parent)?;
    }
    file.append(record).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use tokio::fs;

    fn assert_complete_trace_jsonl(bytes: &[u8], expected_count: usize) {
        let lines = bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(lines.len(), expected_count);
        let mut ids = std::collections::BTreeSet::new();
        for line in lines {
            let value: serde_json::Value = serde_json::from_slice(line).unwrap();
            let id = value["id"].as_u64().unwrap();
            assert!(ids.insert(id), "duplicate trace record id {id}");
        }
        assert_eq!(ids.len(), expected_count);
        assert_eq!(ids, (0..expected_count as u64).collect());
    }

    #[tokio::test]
    async fn trace_sink_concurrent_records_are_indivisible() {
        let temp = tempfile::tempdir().unwrap();
        let sink = JsonlTraceSink::new(temp.path().join("traces/trace.jsonl"), 0, 5);
        let mut writes = Vec::new();
        for id in 0..128 {
            let sink = sink.clone();
            writes.push(tokio::spawn(async move {
                let record = serde_json::to_vec(&serde_json::json!({ "id": id })).unwrap();
                sink.append_record(record).await
            }));
        }
        for write in writes {
            write.await.unwrap().unwrap();
        }

        let bytes = fs::read(sink.path()).await.unwrap();
        assert_complete_trace_jsonl(&bytes, 128);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn renamed_trace_file_is_replaced_by_a_new_one() {
        let temp = tempfile::tempdir().unwrap();
        let sink = JsonlTraceSink::new(temp.path().join("trace.jsonl"), 0, 5);
        let rotated = temp.path().join("trace.jsonl.1");

        sink.append_record(b"{\"id\":0}".to_vec()).await.unwrap();
        fs::rename(sink.path(), &rotated).await.unwrap();
        sink.append_record(b"{\"id\":1}".to_vec()).await.unwrap();

        assert_eq!(fs::read(&rotated).await.unwrap(), b"{\"id\":0}\n");
        assert_eq!(fs::read(sink.path()).await.unwrap(), b"{\"id\":1}\n");
    }

    fn count_lines(path: &Path) -> usize {
        let text = std::fs::read_to_string(path).unwrap();
        for line in text.lines() {
            serde_json::from_str::<serde_json::Value>(line).unwrap();
        }
        text.lines().count()
    }

    #[tokio::test]
    async fn full_trace_file_is_rotated_and_only_the_newest_files_are_kept() {
        let temp = tempfile::tempdir().unwrap();
        let sink = JsonlTraceSink::new(temp.path().join("trace.jsonl"), 100, 2);
        // Ten records of 10 bytes fit into one file.
        let writes = (10..138).map(|id| {
            let sink = sink.clone();
            tokio::spawn(async move { sink.append_record(format!("{{\"n\":{id}}}").into()).await })
        });
        for write in writes.collect::<Vec<_>>() {
            write.await.unwrap().unwrap();
        }
        let mut names = std::fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["trace.jsonl", "trace.jsonl.1", "trace.jsonl.2"]);
        for name in names {
            let path = temp.path().join(name);
            assert!(std::fs::metadata(&path).unwrap().len() <= 100);
            assert!(count_lines(&path) > 0);
        }
        assert_eq!(sink.write_failures(), 0);
    }

    #[tokio::test]
    async fn trace_file_that_cannot_be_rotated_yet_is_used_further() {
        let temp = tempfile::tempdir().unwrap();
        let sink = JsonlTraceSink::new(temp.path().join("trace.jsonl"), 100, 1);
        // A file cannot replace a directory.
        let old_path = temp.path().join("trace.jsonl.1");
        std::fs::create_dir(&old_path).unwrap();
        for _ in 0..50 {
            sink.append_record(b"{\"id\":10}".to_vec()).await.unwrap();
        }
        assert_eq!(count_lines(&sink.path()), 50);
        assert_eq!(sink.write_failures(), 0);

        std::fs::remove_dir(&old_path).unwrap();
        sink.append_record(b"{\"id\":10}".to_vec()).await.unwrap();
        assert_eq!(count_lines(&old_path), 50);
        assert_eq!(count_lines(&sink.path()), 1);
    }

    #[tokio::test]
    async fn half_a_record_does_not_damage_the_next_one() {
        let temp = tempfile::tempdir().unwrap();
        let sink = JsonlTraceSink::new(temp.path().join("trace.jsonl"), 0, 5);
        std::fs::write(sink.path(), b"{\"id\":0}\n{\"id").unwrap();
        sink.append_record(b"{\"id\":1}".to_vec()).await.unwrap();
        assert_eq!(
            std::fs::read(sink.path()).unwrap(),
            b"{\"id\":0}\n{\"id\n{\"id\":1}\n"
        );
    }

    #[tokio::test]
    async fn lost_records_are_counted() {
        let temp = tempfile::tempdir().unwrap();
        let sink = JsonlTraceSink::new(temp.path().join("trace.jsonl"), 0, 5);
        std::fs::create_dir(sink.path()).unwrap();
        for _ in 0..3 {
            assert!(sink.append_record(b"{}".to_vec()).await.is_err());
        }
        assert_eq!(sink.write_failures(), 3);
        std::fs::remove_dir(sink.path()).unwrap();
        sink.append_record(b"{}".to_vec()).await.unwrap();
        assert_eq!(sink.write_failures(), 3);
        assert_eq!(count_lines(&sink.path()), 1);
    }
}
