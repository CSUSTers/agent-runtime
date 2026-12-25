use super::records::{AuditRecord, AuditTransaction, TimedAuditRecord};
use super::{AuditCompletion, AuditStart};
use crate::{fetch_broker::log, jsonl_file::JsonlFile};
use std::{
    fmt, io,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::SystemTime,
};

/// The system error of a record that could not be written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditError(String);

impl fmt::Display for AuditError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "audit record cannot be written: {}", self.0)
    }
}

impl std::error::Error for AuditError {}

impl From<io::Error> for AuditError {
    fn from(error: io::Error) -> Self {
        Self(error.to_string())
    }
}

pub trait AuditWriter: Send {
    fn append(&mut self, serialized_record: &[u8]) -> io::Result<()>;
}

#[derive(Clone)]
pub struct JsonlAuditSink {
    state: Arc<Mutex<AuditState>>,
}

struct AuditState {
    writer: Box<dyn AuditWriter>,
    outage: Option<Outage>,
}

/// The time since a record could not be written.
struct Outage {
    since: SystemTime,
    lost_records: u64,
}

struct FileAuditWriter {
    file: JsonlFile,
}

impl AuditWriter for FileAuditWriter {
    fn append(&mut self, serialized_record: &[u8]) -> io::Result<()> {
        let mut line = Vec::with_capacity(serialized_record.len() + 1);
        line.extend_from_slice(serialized_record);
        line.push(b'\n');
        self.file.append(&line)?.sync_data()
    }
}

impl JsonlAuditSink {
    /// When the file would exceed `max_bytes`, it becomes `<path>.1`, and at most `max_files` old
    /// files are kept. A `max_bytes` of 0 turns that off.
    pub fn open(path: impl Into<PathBuf>, max_bytes: u64, max_files: u32) -> io::Result<Self> {
        let mut file = JsonlFile::new(path.into(), max_bytes, max_files, |error| {
            log::event(
                "audit file cannot be renamed; it grows beyond its limit",
                error,
            );
        });
        file.open()?;
        Ok(Self::with_writer(FileAuditWriter { file }))
    }

    pub fn with_writer<W>(writer: W) -> Self
    where
        W: AuditWriter + 'static,
    {
        Self {
            state: Arc::new(Mutex::new(AuditState {
                writer: Box::new(writer),
                outage: None,
            })),
        }
    }

    pub async fn begin(&self, start: AuditStart) -> Result<AuditTransaction, AuditError> {
        self.blocking(move |state| {
            state.persist(AuditRecord::Start(&start))?;
            Ok(AuditTransaction(start))
        })
        .await
    }

    pub async fn complete(
        &self,
        transaction: AuditTransaction,
        completion: AuditCompletion,
    ) -> Result<(), AuditError> {
        self.blocking(move |state| {
            state.persist(AuditRecord::Completion {
                start: &transaction.0,
                completion: &completion,
            })
        })
        .await
    }

    /// Whether records can be written. After a failure this tries it again.
    pub async fn check(&self) -> Result<(), AuditError> {
        self.blocking(AuditState::end_outage).await
    }

    async fn blocking<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut AuditState) -> Result<T, AuditError> + Send + 'static,
    ) -> Result<T, AuditError> {
        let state = Arc::clone(&self.state);
        tokio::task::spawn_blocking(move || {
            action(&mut state.lock().unwrap_or_else(PoisonError::into_inner))
        })
        .await
        .map_err(|error| AuditError(error.to_string()))?
    }
}

impl AuditState {
    fn persist(&mut self, record: AuditRecord<'_>) -> Result<(), AuditError> {
        let result = self.end_outage().and_then(|()| self.write(record));
        if result.is_err()
            && let Some(outage) = &mut self.outage
        {
            outage.lost_records += 1;
        }
        result
    }

    fn end_outage(&mut self) -> Result<(), AuditError> {
        let Some(outage) = &self.outage else {
            return Ok(());
        };
        let lost_records = outage.lost_records;
        self.write(AuditRecord::Outage {
            since_unix_ms: unix_ms(outage.since),
            lost_records,
        })?;
        self.outage = None;
        log::event(
            "audit records are written again",
            format_args!("{lost_records} records were lost"),
        );
        Ok(())
    }

    fn write(&mut self, record: AuditRecord<'_>) -> Result<(), AuditError> {
        let now = SystemTime::now();
        let record = TimedAuditRecord {
            unix_time_ms: unix_ms(now),
            record,
        };
        let serialized = serde_json::to_vec(&record).expect("records are plain data");
        self.writer.append(&serialized).map_err(|error| {
            if self.outage.is_none() {
                log::event("audit record cannot be written", &error);
                self.outage = Some(Outage {
                    since: now,
                    lost_records: 0,
                });
            }
            AuditError::from(error)
        })
    }
}

fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}
