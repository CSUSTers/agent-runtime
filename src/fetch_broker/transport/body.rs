use super::http::UpstreamStream;
use crate::{
    audit::AuditBodyDigest,
    fetch_policy::{ApprovedTarget, ReviewedTarget},
};
use bytes::Bytes;
use futures_util::Stream;
use http::{HeaderMap, Method, StatusCode};
use sha2::{Digest as _, Sha256};
use std::{
    fmt,
    net::IpAddr,
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};
use tokio::sync::mpsc;

const UPLOAD_QUEUE_CAPACITY: usize = 4;
pub type ResponseStream = Pin<Box<dyn Stream<Item = Result<Bytes, ConnectError>> + Send>>;

/// The request body on its way to the upstream. It ends with an error if the sender goes away
/// before `finish`, so that an interrupted upload never looks complete.
pub struct BodyStream {
    chunks: mpsc::Receiver<Bytes>,
    finished: Arc<AtomicBool>,
    length: Option<u64>,
    sent: Arc<Mutex<BodyDigest>>,
}

/// The part of a request body that the upstream connection has taken.
#[derive(Default)]
pub(crate) struct BodyDigest {
    hasher: Sha256,
    bytes: u64,
}

impl BodyDigest {
    pub(crate) fn add(&mut self, chunk: &[u8]) {
        self.bytes += chunk.len() as u64;
        self.hasher.update(chunk);
    }

    pub(crate) fn snapshot(&self) -> AuditBodyDigest {
        AuditBodyDigest {
            request_body_bytes: self.bytes,
            request_body_sha256: crate::hex_string(&self.hasher.clone().finalize()),
        }
    }
}

pub(crate) struct BodySender {
    chunks: mpsc::Sender<Bytes>,
    finished: Arc<AtomicBool>,
}

impl BodyStream {
    pub fn empty() -> Self {
        let (sender, body) = body_channel(Some(0), Arc::default());
        sender.finish();
        body
    }

    /// `None` if the length is only known at the end of the body.
    pub fn length(&self) -> Option<u64> {
        self.length
    }
}

impl BodySender {
    pub(crate) async fn send(&self, chunk: Bytes) -> Result<(), mpsc::error::SendError<Bytes>> {
        self.chunks.send(chunk).await
    }

    pub(crate) fn finish(self) {
        self.finished.store(true, Ordering::Release);
    }
}

impl Stream for BodyStream {
    type Item = Result<Bytes, ConnectError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.chunks.poll_recv(context).map(|chunk| match chunk {
            Some(chunk) => {
                self.sent
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .add(&chunk);
                Some(Ok(chunk))
            }
            None if self.finished.load(Ordering::Acquire) => None,
            None => Some(Err(ConnectError::Failed)),
        })
    }
}

pub(crate) fn body_channel(
    length: Option<u64>,
    sent: Arc<Mutex<BodyDigest>>,
) -> (BodySender, BodyStream) {
    let (sender, receiver) = mpsc::channel(UPLOAD_QUEUE_CAPACITY);
    let finished = Arc::new(AtomicBool::new(false));
    (
        BodySender {
            chunks: sender,
            finished: Arc::clone(&finished),
        },
        BodyStream {
            chunks: receiver,
            finished,
            length,
            sent,
        },
    )
}

#[derive(Clone, Debug)]
pub struct ReviewedRequest {
    pub method: Method,
    pub target: ReviewedTarget,
    pub headers: HeaderMap,
}

pub struct UpstreamResponse {
    pub status: StatusCode,
    pub reason: String,
    pub headers: HeaderMap,
    pub body: ResponseStream,
}

impl UpstreamResponse {
    pub fn from_chunks<I>(status: StatusCode, headers: HeaderMap, chunks: I) -> Self
    where
        I: IntoIterator<Item = Result<Bytes, ConnectError>>,
        I::IntoIter: Send + 'static,
    {
        Self {
            status,
            reason: status.canonical_reason().unwrap_or_default().to_string(),
            headers,
            body: Box::pin(futures_util::stream::iter(chunks)),
        }
    }
}

impl fmt::Debug for UpstreamResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpstreamResponse")
            .field("status", &self.status)
            .field("reason", &self.reason)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveError {
    Timeout,
    Failed,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Timeout => "DNS resolution timed out",
            Self::Failed => "DNS resolution failed",
        })
    }
}

impl std::error::Error for ResolveError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectError {
    Timeout,
    Tls,
    Failed,
}

impl fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Timeout => "upstream connection timed out",
            Self::Tls => "upstream TLS handshake failed",
            Self::Failed => "upstream connection failed",
        })
    }
}

impl std::error::Error for ConnectError {}

pub trait Resolver: Send + Sync {
    fn resolve_all(
        &self,
        host: &str,
    ) -> impl std::future::Future<Output = Result<Vec<IpAddr>, ResolveError>> + Send;
}

pub trait PinnedConnector: Send + Sync {
    /// Opens a connection for a tunnel. Every byte in it comes from the client or the server.
    fn connect(
        &self,
        _target: ApprovedTarget,
    ) -> impl std::future::Future<Output = Result<UpstreamStream, ConnectError>> + Send {
        async { Err(ConnectError::Failed) }
    }

    fn execute(
        &self,
        request: ReviewedRequest,
        target: ApprovedTarget,
        body: BodyStream,
    ) -> impl std::future::Future<Output = Result<UpstreamResponse, ConnectError>> + Send;
}
