use crate::fetch_policy::{ApprovedTarget, ReviewedHeaders, ReviewedTarget};
use bytes::Bytes;
use futures_util::Stream;
use http::{HeaderMap, Method, StatusCode};
use std::{
    fmt,
    net::IpAddr,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::sync::mpsc;

const UPLOAD_QUEUE_CAPACITY: usize = 4;
pub type ResponseStream = Pin<Box<dyn Stream<Item = Result<Bytes, ConnectError>> + Send>>;

pub struct BodyStream(mpsc::Receiver<Bytes>);

impl BodyStream {
    pub fn empty() -> Self {
        body_channel().1
    }
}

impl Stream for BodyStream {
    type Item = Result<Bytes, ConnectError>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(context).map(|chunk| chunk.map(Ok))
    }
}

pub(crate) fn body_channel() -> (mpsc::Sender<Bytes>, BodyStream) {
    let (sender, receiver) = mpsc::channel(UPLOAD_QUEUE_CAPACITY);
    (sender, BodyStream(receiver))
}

#[derive(Clone, Debug)]
pub struct ReviewedRequest {
    pub method: Method,
    pub target: ReviewedTarget,
    pub headers: ReviewedHeaders,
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
    PeerMismatch,
    Failed,
}

impl fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Timeout => "upstream connection timed out",
            Self::PeerMismatch => "upstream peer did not match the reviewed address",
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
    fn execute(
        &self,
        request: ReviewedRequest,
        target: ApprovedTarget,
        body: BodyStream,
    ) -> impl std::future::Future<Output = Result<UpstreamResponse, ConnectError>> + Send;
}
