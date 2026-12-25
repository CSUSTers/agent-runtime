#[cfg(target_os = "linux")]
mod control;
#[cfg(target_os = "linux")]
mod proxy;
#[cfg(target_os = "linux")]
mod session;

#[cfg(target_os = "linux")]
pub use proxy::run_proxy;

use super::{FetchCli, FetchError, FetchErrorKind};
use tokio::io::{AsyncRead, AsyncWrite};

#[cfg(target_os = "linux")]
use super::body::PreparedBody;
#[cfg(target_os = "linux")]
use crate::{
    fetch_limits::{DEFAULT_REQUEST_BYTES, DEFAULT_TIMEOUT, MAX_TIMEOUT, REQUEST_BYTES_VARIABLE},
    fetch_protocol::{LocalClientFrame, write_local_client_frame},
    runtime_fetch_proxy::COMMAND_CONTROL_CANCEL_GRACE,
};
#[cfg(target_os = "linux")]
use tokio::{
    net::unix::OwnedWriteHalf,
    time::{Instant, sleep_until, timeout},
};

#[cfg(target_os = "linux")]
const NO_MORE_REQUESTS: &str = "the runtime takes no more requests, this command may have used up its number of fetch requests";

#[cfg(target_os = "linux")]
pub(crate) async fn send_frame(
    writer: &mut OwnedWriteHalf,
    frame: &LocalClientFrame,
) -> Result<(), FetchError> {
    write_local_client_frame(writer, frame)
        .await
        .map_err(|error| network(format!("fetch protocol failed: {error}")))
}

pub async fn run_fetch<I, O, E>(
    cli: FetchCli,
    mut stdin: I,
    mut stdout: O,
    mut stderr: E,
) -> Result<(), FetchError>
where
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (&cli, &mut stdin, &mut stdout, &mut stderr);
        Err(FetchError::new(
            FetchErrorKind::NetworkProtocol,
            "fetch requires Linux Unix-domain descriptor passing and is unavailable on this platform",
        ))
    }
    #[cfg(target_os = "linux")]
    {
        run_linux(cli, &mut stdin, &mut stdout, &mut stderr).await
    }
}

#[cfg(target_os = "linux")]
async fn run_linux<I, O, E>(
    mut cli: FetchCli,
    stdin: &mut I,
    stdout: &mut O,
    stderr: &mut E,
) -> Result<(), FetchError>
where
    I: AsyncRead + Unpin,
    O: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    if cli.timeout.is_some_and(|timeout| timeout > MAX_TIMEOUT) {
        cli.timeout = Some(MAX_TIMEOUT);
        let note = format!(
            "fetch: note: timeout reduced to the maximum of {}s\n",
            MAX_TIMEOUT.as_secs()
        );
        session::inform(stderr, &note).await;
    }
    let multipart_boundary = cli
        .headers
        .iter()
        .find(|(name, _)| name == http::header::CONTENT_TYPE)
        .and_then(|(_, value)| value.to_str().ok())
        .and_then(|value| value.strip_prefix("multipart/form-data; boundary="));
    let body = PreparedBody::prepare(cli.body.clone(), multipart_boundary, max_request_bytes())?;
    let packet = session::control_packet(&cli, body.declared_len())?;
    let total_timeout = cli.timeout.unwrap_or(DEFAULT_TIMEOUT);
    let started = Instant::now();
    let control = control::control_fd()?;
    let stream = control::create_and_transfer_session(control, &packet)?;
    let (mut reader, mut writer) = stream.into_split();
    let deadline = started + total_timeout;
    let mut operation = Box::pin(session::execute(
        &cli,
        body,
        stdin,
        stdout,
        stderr,
        &mut reader,
        &mut writer,
    ));
    let result = tokio::select! {
        biased;
        _ = sleep_until(deadline) => Err(timed_out()),
        signal = tokio::signal::ctrl_c() => {
            let _ = signal;
            Err(FetchError::new(FetchErrorKind::BrokenPipe, "fetch canceled"))
        }
        result = operation.as_mut() => result,
    };
    let cancel = matches!(
        result.as_ref().err().map(FetchError::kind),
        Some(
            FetchErrorKind::Timeout
                | FetchErrorKind::BrokenPipe
                | FetchErrorKind::Policy
                | FetchErrorKind::OutputIo
        )
    );
    drop(operation);
    if cancel {
        let cancellation = write_local_client_frame(&mut writer, &LocalClientFrame::Cancel);
        let _ = timeout(COMMAND_CONTROL_CANCEL_GRACE, cancellation).await;
    }
    result
}

/// The runtime and the broker enforce the limit. Knowing it here only saves the upload.
#[cfg(target_os = "linux")]
fn max_request_bytes() -> u64 {
    std::env::var(REQUEST_BYTES_VARIABLE)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_REQUEST_BYTES)
}

#[cfg(target_os = "linux")]
fn network(message: impl Into<String>) -> FetchError {
    FetchError::new(FetchErrorKind::NetworkProtocol, message)
}

#[cfg(target_os = "linux")]
fn timed_out() -> FetchError {
    FetchError::new(FetchErrorKind::Timeout, "fetch timed out")
}
