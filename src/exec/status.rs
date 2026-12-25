use std::{fmt, io, pin::Pin, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt as _};

pub const EXEC_STATUS_RECORD_BYTES: usize = 4;
pub const EXEC_STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
pub const EXEC_NAMESPACE_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const EXEC_STATUS_VERSION: u8 = 1;
const EXEC_STATUS_FAILURE_KIND: u8 = 1;
const EXEC_STATUS_READY_KIND: u8 = 2;
pub(super) const EXEC_STATUS_READY: [u8; EXEC_STATUS_RECORD_BYTES] =
    [EXEC_STATUS_VERSION, EXEC_STATUS_READY_KIND, 0, 0];
const EXEC_STATUS_READ_BYTES: usize = EXEC_STATUS_RECORD_BYTES * 2 + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ExecInitStage {
    StatusCloexec = 1,
    ConfigRead,
    ConfigDecode,
    CgroupJoin,
    Rlimit,
    CloseInheritedFds,
    NoNewPrivs,
    Seccomp,
    TargetExec,
    NamespaceEnter,
    MountRoot,
    Landlock,
    WorkingDirectory,
}

impl ExecInitStage {
    pub const ALL: [Self; 13] = [
        Self::StatusCloexec,
        Self::ConfigRead,
        Self::ConfigDecode,
        Self::CgroupJoin,
        Self::Rlimit,
        Self::CloseInheritedFds,
        Self::NoNewPrivs,
        Self::Seccomp,
        Self::TargetExec,
        Self::NamespaceEnter,
        Self::MountRoot,
        Self::Landlock,
        Self::WorkingDirectory,
    ];

    fn from_wire(value: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|stage| *stage as u8 == value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecStatusRecord {
    pub stage: ExecInitStage,
    /// 0 if no system error is known.
    pub errno: u8,
}

impl ExecStatusRecord {
    pub fn encode(self) -> [u8; EXEC_STATUS_RECORD_BYTES] {
        [
            EXEC_STATUS_VERSION,
            EXEC_STATUS_FAILURE_KIND,
            self.stage as u8,
            self.errno,
        ]
    }

    pub fn decode(bytes: [u8; EXEC_STATUS_RECORD_BYTES]) -> Result<Self, ExecStartupChannelError> {
        if bytes[0] != EXEC_STATUS_VERSION || bytes[1] != EXEC_STATUS_FAILURE_KIND {
            return Err(ExecStartupChannelError::Malformed);
        }
        let stage = ExecInitStage::from_wire(bytes[2]).ok_or(ExecStartupChannelError::Malformed)?;
        Ok(Self {
            stage,
            errno: bytes[3],
        })
    }
}

impl ExecStatusRecord {
    pub fn io_error(&self) -> Option<io::Error> {
        (self.errno != 0).then(|| io::Error::from_raw_os_error(self.errno.into()))
    }
}

impl fmt::Display for ExecStatusRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "exec helper failed at {:?}", self.stage)?;
        if let Some(error) = self.io_error() {
            write!(formatter, ": {error}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecStartupOutcome {
    TargetExecSucceeded,
    HelperFailed(ExecStatusRecord),
}

#[derive(Debug)]
pub enum ExecStartupChannelError {
    Timeout,
    PrematureExit,
    Malformed,
    ReadFailed(io::Error),
}

impl fmt::Display for ExecStartupChannelError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Timeout => "exec helper status deadline exceeded",
            Self::PrematureExit => "exec helper exited before target exec was ready",
            Self::Malformed => "exec helper status is malformed",
            Self::ReadFailed(_) => "exec helper status read failed",
        })
    }
}

impl std::error::Error for ExecStartupChannelError {}

/// The status pipe of a launcher, and how long the launcher may take.
pub(super) struct StartupStatus {
    pub(super) pipe: Pin<Box<dyn AsyncRead + Send>>,
    pub(super) timeout: Duration,
}

/// Reads until the end, because only that shows that the target has replaced the launcher.
pub async fn await_exec_status<R>(
    reader: &mut R,
    deadline: Duration,
) -> Result<ExecStartupOutcome, ExecStartupChannelError>
where
    R: AsyncRead + Unpin,
{
    tokio::time::timeout(deadline, read_to_eof(reader))
        .await
        .map_err(|_| ExecStartupChannelError::Timeout)?
}

async fn read_to_eof<R>(reader: &mut R) -> Result<ExecStartupOutcome, ExecStartupChannelError>
where
    R: AsyncRead + Unpin,
{
    let mut payload = [0_u8; EXEC_STATUS_READ_BYTES];
    let mut length = 0_usize;
    loop {
        if length == payload.len() {
            return Err(ExecStartupChannelError::Malformed);
        }
        let count = reader
            .read(&mut payload[length..])
            .await
            .map_err(ExecStartupChannelError::ReadFailed)?;
        if count == 0 {
            break;
        }
        length += count;
    }
    decode_payload(&payload[..length])
}

fn decode_payload(payload: &[u8]) -> Result<ExecStartupOutcome, ExecStartupChannelError> {
    if payload.is_empty() {
        return Err(ExecStartupChannelError::PrematureExit);
    }
    let after_ready = payload.strip_prefix(&EXEC_STATUS_READY);
    if after_ready == Some(&[]) {
        return Ok(ExecStartupOutcome::TargetExecSucceeded);
    }
    let bytes = after_ready
        .unwrap_or(payload)
        .try_into()
        .map_err(|_| ExecStartupChannelError::Malformed)?;
    let record = ExecStatusRecord::decode(bytes)?;
    if after_ready.is_some() && record.stage != ExecInitStage::TargetExec {
        return Err(ExecStartupChannelError::Malformed);
    }
    Ok(ExecStartupOutcome::HelperFailed(record))
}

#[cfg(target_os = "linux")]
pub(super) fn write_exec_status(record: [u8; EXEC_STATUS_RECORD_BYTES]) -> io::Result<()> {
    use std::{fs::File, io::Write as _, mem::ManuallyDrop, os::fd::FromRawFd as _};

    // Not closed here, because the runtime waits for the end of the pipe.
    let mut pipe = ManuallyDrop::new(unsafe { File::from_raw_fd(super::EXEC_STATUS_FD) });
    pipe.write_all(&record)
}
