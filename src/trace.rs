use std::{
    fs::{File, OpenOptions, create_dir_all, rename},
    io::{self, Read as _, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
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
    path: PathBuf,
    max_bytes: u64,
    max_files: u32,
    state: Mutex<SinkState>,
    write_failures: AtomicU64,
}

#[derive(Default)]
struct SinkState {
    file: Option<CachedTraceFile>,
    /// Records that were lost since the last successful write.
    lost: u64,
}

struct CachedTraceFile {
    file: File,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl CachedTraceFile {
    fn open(path: &PathBuf) -> io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            create_dir_all(parent)?;
        }
        // A failed write can leave half a record. Finish that line, or the next record would
        // become a part of it.
        let unfinished = ends_with_unfinished_line(path);
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        if unfinished {
            file.write_all(b"\n")?;
        }
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt as _;
            let meta = file.metadata()?;
            (meta.dev(), meta.ino())
        };
        Ok(Self {
            file,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        })
    }

    fn matches_path(&self, path: &PathBuf) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            match std::fs::metadata(path) {
                Ok(meta) => meta.dev() == self.dev && meta.ino() == self.ino,
                Err(_) => false,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            true
        }
    }
}

fn ends_with_unfinished_line(path: &Path) -> bool {
    // Opening a FIFO here would block.
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let mut last = *b"\n";
    File::open(path)
        .and_then(|mut file| {
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)
        })
        .is_ok()
        && last != *b"\n"
}

impl JsonlTraceSink {
    /// When the file would exceed `max_bytes`, it becomes `<path>.1`, and at most `max_files` old
    /// files are kept. A `max_bytes` of 0 turns that off.
    pub fn new(path: PathBuf, max_bytes: u64, max_files: u32) -> Self {
        Self {
            inner: Some(Arc::new(TraceSinkInner {
                path,
                max_bytes,
                max_files,
                state: Mutex::default(),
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
    pub(crate) fn path(&self) -> &Path {
        &self.inner.as_ref().unwrap().path
    }
}

impl TraceSinkInner {
    fn append(&self, record: &[u8]) -> io::Result<()> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let result = self.write(&mut state.file, record);
        match &result {
            Ok(()) if state.lost > 0 => {
                warn!(lost = state.lost, "trace records are written again");
                state.lost = 0;
            }
            Ok(()) => {}
            Err(error) => {
                state.file = None;
                if state.lost == 0 {
                    warn!(%error, "trace record cannot be written; further failures are not logged");
                }
                state.lost += 1;
                self.write_failures.fetch_add(1, Ordering::Relaxed);
            }
        }
        result
    }

    fn write(&self, file: &mut Option<CachedTraceFile>, record: &[u8]) -> io::Result<()> {
        // An external log rotation may have moved the file away.
        if !file
            .as_ref()
            .is_some_and(|cached| cached.matches_path(&self.path))
        {
            *file = Some(CachedTraceFile::open(&self.path)?);
        }
        let mut cached = file.as_mut().expect("opened above");
        let size = cached.file.metadata()?.len();
        if self.max_bytes > 0 && size > 0 && size + record.len() as u64 > self.max_bytes {
            self.rotate()?;
            cached = file.insert(CachedTraceFile::open(&self.path)?);
        }
        cached.file.write_all(record)
    }

    fn rotate(&self) -> io::Result<()> {
        for number in (1..self.max_files).rev() {
            match rename(self.old_path(number), self.old_path(number + 1)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        rename(&self.path, self.old_path(1))
    }

    fn old_path(&self, number: u32) -> PathBuf {
        let mut path = self.path.clone().into_os_string();
        path.push(format!(".{number}"));
        path.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert_eq!(count_lines(sink.path()), 1);
    }
}
