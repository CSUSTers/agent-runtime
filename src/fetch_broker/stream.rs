use super::transport::ResponseStream;
use async_compression::tokio::bufread::{BrotliDecoder, GzipDecoder, ZlibDecoder};
use bytes::Bytes;
use futures_util::StreamExt as _;
use std::{
    io,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::{
    io::BufReader,
    io::{AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite},
};
use tokio_util::io::StreamReader;

pub(super) use crate::fetch_protocol::FrameWriter;
use crate::{
    fetch_policy::BudgetTracker,
    fetch_protocol::{BrokerFrame, ProtocolError},
};

const STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug)]
pub(crate) enum StreamError {
    Policy(&'static str),
    Upstream,
    Output(ProtocolError),
}

#[derive(Default)]
pub(crate) struct ResponseProgress {
    network_bytes: AtomicU64,
    decoded_bytes: AtomicU64,
}

impl ResponseProgress {
    pub(crate) fn record_network(&self, bytes: u64) {
        self.network_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn record_decoded(&self, bytes: u64) {
        self.decoded_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> (u64, u64) {
        (
            self.network_bytes.load(Ordering::Relaxed),
            self.decoded_bytes.load(Ordering::Relaxed),
        )
    }
}

/// Returns the number of bytes that were sent on.
pub(crate) async fn forward_response_body<W>(
    body: ResponseStream,
    encoding: Option<ContentEncoding>,
    budgets: BudgetTracker,
    progress: Arc<ResponseProgress>,
    writer: &mut FrameWriter<W>,
) -> Result<u64, StreamError>
where
    W: AsyncWrite + Unpin,
{
    let budgets = Arc::new(Mutex::new(budgets));
    let rejected = Arc::new(OnceLock::new());
    let raw = metered_stream(
        body,
        Arc::clone(&budgets),
        Arc::clone(&rejected),
        Arc::clone(&progress),
    );
    let read_error = |_| {
        rejected.get().map_or(StreamError::Upstream, |message| {
            StreamError::Policy(message)
        })
    };
    let mut reader = BufReader::new(StreamReader::new(raw));
    // An empty body is no valid compressed data, but a normal response to HEAD, for example.
    if reader.fill_buf().await.map_err(read_error)?.is_empty() {
        return Ok(0);
    }
    let mut reader = decoder(reader, encoding);
    let mut buffer = vec![0; STREAM_CHUNK_BYTES];
    loop {
        let read = reader.read(&mut buffer).await.map_err(read_error)?;
        if read == 0 {
            break;
        }
        progress.record_decoded(read as u64);
        budgets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_response_decoded_chunk(read as u64)
            .map_err(|error| StreamError::Policy(error.message()))?;
        writer
            .send(&BrokerFrame::ResponseChunk(Bytes::copy_from_slice(
                &buffer[..read],
            )))
            .await
            .map_err(StreamError::Output)?;
    }
    let (_, decoded_bytes) = progress.snapshot();
    Ok(decoded_bytes)
}

fn metered_stream(
    body: ResponseStream,
    budgets: Arc<Mutex<BudgetTracker>>,
    rejected: Arc<OnceLock<&'static str>>,
    progress: Arc<ResponseProgress>,
) -> impl futures_util::Stream<Item = Result<Bytes, io::Error>> + Send {
    body.map(move |item| match item {
        Ok(chunk) => {
            progress.record_network(chunk.len() as u64);
            let result = budgets
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .record_response_network_chunk(chunk.len() as u64);
            result.map(|()| chunk).map_err(|error| {
                let _ = rejected.set(error.message());
                io::Error::other(error)
            })
        }
        Err(_) => Err(io::Error::other("upstream response failed")),
    })
}

#[derive(Clone, Copy)]
pub(crate) enum ContentEncoding {
    Gzip,
    Deflate,
    Brotli,
}

fn decoder<R>(reader: R, encoding: Option<ContentEncoding>) -> Pin<Box<dyn AsyncRead + Send>>
where
    R: AsyncBufRead + Unpin + Send + 'static,
{
    match encoding {
        None => Box::pin(reader),
        Some(ContentEncoding::Gzip) => {
            let mut decoder = GzipDecoder::new(reader);
            decoder.multiple_members(true);
            Box::pin(decoder)
        }
        Some(ContentEncoding::Deflate) => Box::pin(ZlibDecoder::new(reader)),
        Some(ContentEncoding::Brotli) => Box::pin(BrotliDecoder::new(reader)),
    }
}
