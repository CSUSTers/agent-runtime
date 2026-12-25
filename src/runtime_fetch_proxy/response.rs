use super::{
    OutputCommitGuard, RuntimeFetchProxyError, binding::CommandContext, session::SessionError,
    socket::LocalStream, state_error,
};
use crate::fetch_protocol::{
    BrokerFrame, ClientFrame, FetchResponseEnd, FrameReader, FrameWriter, LocalClientFrame,
    LocalResponseEnd, LocalRuntimeFrame, write_client_frame,
};
use bytes::Bytes;
use std::sync::Arc;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

struct AsyncOutputCommitGuard {
    /// Missing after a write that has panicked or was dropped. The session ends then.
    guard: Option<OutputCommitGuard>,
}

impl AsyncOutputCommitGuard {
    async fn open(
        context: Arc<CommandContext>,
        output_path: String,
    ) -> Result<Self, RuntimeFetchProxyError> {
        let guard = tokio::task::spawn_blocking(move || {
            OutputCommitGuard::with_namespace_key(
                context.workspace_budget.root(),
                &context.namespace_key,
                &output_path,
                &context.workspace_budget,
                context.lifecycle.clone(),
            )
        })
        .await
        .map_err(|_| RuntimeFetchProxyError::new("proxy output setup task failed"))??;
        Ok(Self { guard: Some(guard) })
    }

    async fn write_chunk(&mut self, bytes: Bytes) -> Result<(), RuntimeFetchProxyError> {
        let mut guard = self.guard.take().expect("the last write has ended");
        let (guard, result) = tokio::task::spawn_blocking(move || {
            let result = guard.write_chunk(&bytes);
            (guard, result)
        })
        .await
        .map_err(|_| RuntimeFetchProxyError::new("proxy output write task failed"))?;
        self.guard = Some(guard);
        result
    }

    async fn commit_if_active(mut self) -> Result<(), RuntimeFetchProxyError> {
        let guard = self.guard.take().expect("the last write has ended");
        tokio::task::spawn_blocking(move || guard.commit_if_active())
            .await
            .map_err(|_| RuntimeFetchProxyError::new("proxy output commit task failed"))?
    }

    async fn abort(mut self) {
        if let Some(guard) = self.guard.take() {
            let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
        }
    }
}

impl Drop for AsyncOutputCommitGuard {
    fn drop(&mut self) {
        if let Some(guard) = self.guard.take() {
            tokio::task::spawn_blocking(move || drop(guard));
        }
    }
}

pub(super) async fn relay_response(
    local_reader: &mut FrameReader<&LocalStream>,
    writer: &mut FrameWriter<&LocalStream>,
    broker_reader: FrameReader<OwnedReadHalf>,
    broker_writer: OwnedWriteHalf,
    output_path: Option<String>,
    check_status: bool,
    context: &Arc<CommandContext>,
) -> Result<(), SessionError> {
    let mut output = match output_path {
        Some(path) => Some(AsyncOutputCommitGuard::open(Arc::clone(context), path).await?),
        None => None,
    };
    let received = receive_response(
        local_reader,
        writer,
        broker_reader,
        broker_writer,
        output.as_mut(),
    )
    .await;
    let keep_output = matches!(received, Ok((_, status)) if !check_status || status < 400);
    let output_committed = match output {
        Some(output) if keep_output => {
            output.commit_if_active().await?;
            true
        }
        // The temporary file is gone before the command gets the answer.
        Some(output) => {
            output.abort().await;
            false
        }
        None => false,
    };
    let (end, _) = received?;
    let end = LocalRuntimeFrame::ResponseEnd(LocalResponseEnd {
        protocol_version: end.protocol_version,
        body_bytes: end.body_bytes,
        output_committed,
    });
    Ok(writer.send_local(&end).await?)
}

/// Forwards the response up to its end, and returns the end and the status.
async fn receive_response(
    local_reader: &mut FrameReader<&LocalStream>,
    writer: &mut FrameWriter<&LocalStream>,
    mut broker_reader: FrameReader<OwnedReadHalf>,
    mut broker_writer: OwnedWriteHalf,
    mut output: Option<&mut AsyncOutputCommitGuard>,
) -> Result<(FetchResponseEnd, u16), SessionError> {
    let mut status = None;
    let mut received = 0_u64;
    loop {
        let frame = tokio::select! {
            biased;
            local_frame = local_reader.local_client_frame() => {
                let _ = write_client_frame(&mut broker_writer, &ClientFrame::Cancel).await;
                return Err(match local_frame {
                    Ok(LocalClientFrame::Cancel) => {
                        RuntimeFetchProxyError::network("local session was canceled")
                    }
                    _ => state_error("local request frame follows BodyEnd"),
                }
                .into());
            }
            frame = broker_reader.broker_frame() => frame?,
        };
        match (frame, status) {
            (BrokerFrame::ResponseHead(head), None) => {
                status = Some(head.status);
                writer
                    .send_local(&LocalRuntimeFrame::ResponseHead(head))
                    .await?;
            }
            (BrokerFrame::ResponseChunk(bytes), Some(_)) => {
                received += bytes.len() as u64;
                match &mut output {
                    Some(output) => output.write_chunk(bytes).await?,
                    None => {
                        writer
                            .send_local(&LocalRuntimeFrame::ResponseChunk(bytes))
                            .await?
                    }
                }
            }
            (BrokerFrame::ResponseEnd(end), Some(status)) if end.body_bytes == received => {
                return Ok((end, status));
            }
            (BrokerFrame::ResponseEnd(_), Some(_)) => {
                return Err(
                    state_error("broker response length does not match streamed body").into(),
                );
            }
            (BrokerFrame::Error(error), _) => return Err(SessionError::Broker(error)),
            _ => return Err(state_error("broker response frame is out of order").into()),
        }
    }
}
