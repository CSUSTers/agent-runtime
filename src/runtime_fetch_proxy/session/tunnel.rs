use super::{BrokerLink, SessionError};
use crate::{
    fetch_protocol::{
        BrokerFrame, ClientFrame, FrameReader, FrameWriter, LocalClientFrame, LocalResponseEnd,
        LocalRuntimeFrame, write_client_frame,
    },
    runtime_fetch_proxy::{RuntimeFetchProxyError, socket::LocalStream, state_error},
};

/// Unlike the bodies of a request and its response, both directions run at the same time.
pub(super) async fn relay(
    local_reader: &mut FrameReader<&LocalStream>,
    writer: &mut FrameWriter<&LocalStream>,
    broker: BrokerLink,
) -> Result<(), SessionError> {
    let BrokerLink {
        mut frames,
        writer: mut broker_writer,
    } = broker;
    let upload = async {
        loop {
            let frame = match local_reader.local_client_frame().await? {
                LocalClientFrame::BodyChunk(bytes) => ClientFrame::BodyChunk(bytes),
                LocalClientFrame::BodyEnd => ClientFrame::BodyEnd,
                LocalClientFrame::Cancel => {
                    return Err(
                        RuntimeFetchProxyError::network("local session was canceled").into(),
                    );
                }
            };
            if write_client_frame(&mut broker_writer, &frame)
                .await
                .is_err()
            {
                // The broker has closed the connection and says why in the other direction.
                std::future::pending::<()>().await;
            }
        }
    };
    let download = async {
        loop {
            let frame = match frames.broker_frame().await? {
                BrokerFrame::ResponseHead(head) => LocalRuntimeFrame::ResponseHead(head),
                BrokerFrame::ResponseChunk(chunk) => LocalRuntimeFrame::ResponseChunk(chunk),
                BrokerFrame::ResponseEnd(end) => {
                    let end = LocalRuntimeFrame::ResponseEnd(LocalResponseEnd {
                        protocol_version: end.protocol_version,
                        body_bytes: end.body_bytes,
                        output_committed: false,
                    });
                    return Ok(writer.send_local(&end).await?);
                }
                BrokerFrame::Error(error) => return Err(SessionError::Broker(error)),
                _ => return Err(state_error("broker frame does not belong to a tunnel").into()),
            };
            writer.send_local(&frame).await?;
        }
    };
    // Dropping the connection to the broker ends the tunnel there.
    tokio::select! {
        biased;
        result = download => result,
        result = upload => result,
    }
}
