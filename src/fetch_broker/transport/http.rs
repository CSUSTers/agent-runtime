use super::{BodyStream, ConnectError, PinnedConnector, ReviewedRequest, UpstreamResponse};
use crate::fetch_policy::{ApprovedTarget, TargetHost};
use bytes::Bytes;
use futures_util::StreamExt as _;
use http::{HeaderValue, Method, Request, header};
use http_body_util::{BodyExt, Empty, StreamBody, combinators::BoxBody};
use hyper::{body::Frame, client::conn::http1};
use hyper_util::rt::TokioIo;
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName},
};
use std::{
    fmt, io,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpSocket, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use tokio_rustls::{TlsConnector, client::TlsStream};
use tokio_util::{either::Either, sync::CancellationToken};
use url::Position;

#[derive(Clone)]
pub struct PinnedHttpClient {
    connect_timeout: Duration,
    first_byte_timeout: Duration,
    tls: Arc<ClientConfig>,
}

impl PinnedHttpClient {
    /// The connect timeout covers TCP and TLS for all addresses together. The first byte timeout
    /// starts once the connection is open and the request body is handed over completely.
    pub fn new(connect_timeout: Duration, first_byte_timeout: Duration) -> Self {
        let tls = tls_config(Vec::new()).expect("no additional root is invalid");
        Self {
            connect_timeout,
            first_byte_timeout,
            tls,
        }
    }
}

/// Trusts the public certificate authorities and the additional ones.
pub(crate) fn tls_config(
    additional: Vec<CertificateDer<'static>>,
) -> Result<Arc<ClientConfig>, rustls::Error> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for root in additional {
        roots.add(root)?;
    }
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

type UpstreamRequest = Request<BoxBody<Bytes, ConnectError>>;
pub type UpstreamStream = Either<TcpStream, TlsStream<TcpStream>>;

/// A TCP and TLS handshake with a distant server takes a few hundred milliseconds.
const MIN_ADDRESS_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) const RECEIVE_BUFFER_BYTES: u32 = 1024 * 1024;

/// The receive buffers count for the memory limit of the broker, see docs/deployment.md. A new
/// kernel lets each of them grow to 32 MiB by itself.
fn new_socket(address: SocketAddr) -> io::Result<TcpSocket> {
    let new = || match address {
        SocketAddr::V4(_) => TcpSocket::new_v4(),
        SocketAddr::V6(_) => TcpSocket::new_v6(),
    };
    let socket = new()?;
    socket.set_recv_buffer_size(RECEIVE_BUFFER_BYTES)?;
    if socket.recv_buffer_size()? < RECEIVE_BUFFER_BYTES {
        // An older kernel allows so little that distant servers would be slow. There, the buffer
        // only grows to 6 MiB.
        return new();
    }
    Ok(socket)
}

impl fmt::Debug for PinnedHttpClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PinnedHttpClient")
    }
}

impl PinnedConnector for PinnedHttpClient {
    async fn connect(&self, target: ApprovedTarget) -> Result<UpstreamStream, ConnectError> {
        self.connect_any(&target, None).await
    }

    async fn execute(
        &self,
        request: ReviewedRequest,
        target: ApprovedTarget,
        body: BodyStream,
    ) -> Result<UpstreamResponse, ConnectError> {
        let (request, body_sent) = build_request(request, body)?;
        let server_name = if target.reviewed.url.scheme() == "https" {
            Some(match &target.reviewed.host {
                TargetHost::Name(name) => {
                    ServerName::try_from(name.clone()).map_err(|_| ConnectError::Failed)?
                }
                TargetHost::Address(address) => ServerName::IpAddress((*address).into()),
            })
        } else {
            None
        };
        let stream = self.connect_any(&target, server_name.as_ref()).await?;
        self.exchange(stream, request, body_sent).await
    }
}

impl PinnedHttpClient {
    /// Tries the addresses in order. An address that does not answer only uses up its share of the
    /// connect timeout. Nothing of the request has been sent at this point.
    async fn connect_any(
        &self,
        target: &ApprovedTarget,
        server_name: Option<&ServerName<'static>>,
    ) -> Result<UpstreamStream, ConnectError> {
        let addresses = &target.addresses;
        let deadline = Instant::now() + self.connect_timeout;
        let mut last_error = ConnectError::Failed;
        for (index, address) in addresses.iter().enumerate() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ConnectError::Timeout);
            }
            let share = remaining / (addresses.len() - index) as u32;
            match timeout(
                share.max(MIN_ADDRESS_TIMEOUT).min(remaining),
                self.connect_to(target, *address, server_name),
            )
            .await
            {
                Ok(Ok(stream)) => return Ok(stream),
                Ok(Err(error)) if last_error != ConnectError::Timeout => last_error = error,
                Ok(Err(_)) => {}
                Err(_) => last_error = ConnectError::Timeout,
            }
        }
        Err(last_error)
    }

    async fn connect_to(
        &self,
        target: &ApprovedTarget,
        address: SocketAddr,
        server_name: Option<&ServerName<'static>>,
    ) -> Result<UpstreamStream, ConnectError> {
        let socket = new_socket(address).map_err(|_| ConnectError::Failed)?;
        let stream = socket
            .connect(address)
            .await
            .map_err(|_| ConnectError::Failed)?;
        // Closing the connection also discards what the server has not read, so that the system
        // does not keep it.
        stream.set_zero_linger().map_err(|_| ConnectError::Failed)?;
        target.record_connection(address.ip());
        match server_name {
            None => Ok(Either::Left(stream)),
            Some(server_name) => {
                TlsConnector::from(target.tls.as_ref().unwrap_or(&self.tls).clone())
                    .connect(server_name.clone(), stream)
                    .await
                    .map(Either::Right)
                    .map_err(|_| ConnectError::Tls)
            }
        }
    }

    async fn exchange(
        &self,
        stream: UpstreamStream,
        request: UpstreamRequest,
        body_sent: CancellationToken,
    ) -> Result<UpstreamResponse, ConnectError> {
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|_| ConnectError::Failed)?;
        let driver = ConnectionAbort(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let response = tokio::select! {
            biased;
            response = sender.send_request(request) => {
                response.map_err(|_| ConnectError::Failed)?
            }
            _ = async {
                body_sent.cancelled().await;
                tokio::time::sleep(self.first_byte_timeout).await;
            } => return Err(ConnectError::Timeout),
        };
        let (parts, body) = response.into_parts();
        Ok(UpstreamResponse {
            status: parts.status,
            reason: parts
                .status
                .canonical_reason()
                .unwrap_or_default()
                .to_string(),
            headers: parts.headers,
            body: Box::pin(futures_util::stream::unfold(
                (body, driver),
                |(mut body, driver)| async move {
                    loop {
                        match body.frame().await {
                            Some(Ok(frame)) => match frame.into_data() {
                                Ok(data) => return Some((Ok(data), (body, driver))),
                                Err(_) => continue,
                            },
                            Some(Err(_)) => {
                                return Some((Err(ConnectError::Failed), (body, driver)));
                            }
                            None => return None,
                        }
                    }
                },
            )),
        })
    }
}

fn build_request(
    request: ReviewedRequest,
    body: BodyStream,
) -> Result<(UpstreamRequest, CancellationToken), ConnectError> {
    let url = &request.target.url;
    let path = &url[Position::BeforePath..Position::AfterQuery];
    let host = &url[Position::BeforeHost..Position::AfterPort];
    let mut headers = request.headers;
    headers.insert(
        header::HOST,
        HeaderValue::from_str(host).map_err(|_| ConnectError::Failed)?,
    );
    headers.insert(header::CONNECTION, HeaderValue::from_static("close"));
    // hyper sends no body with GET and HEAD unless one of the two headers announces it.
    match body.length() {
        Some(0) => {
            if matches!(request.method, Method::POST | Method::PUT | Method::PATCH) {
                headers.insert(header::CONTENT_LENGTH, HeaderValue::from(0));
            }
        }
        Some(length) => {
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
        }
        None => {
            headers.insert(
                header::TRANSFER_ENCODING,
                HeaderValue::from_static("chunked"),
            );
        }
    }
    let body_sent = CancellationToken::new();
    let body = if body.length() == Some(0) {
        body_sent.cancel();
        Empty::new().map_err(|never| match never {}).boxed()
    } else {
        // hyper does not poll for the end of a body whose length it knows, but it always drops it.
        let sent = body_sent.clone().drop_guard();
        BodyExt::boxed(StreamBody::new(body.map(move |chunk| {
            let _ = &sent;
            chunk.map(Frame::data)
        })))
    };
    Request::builder()
        .method(request.method)
        .uri(path)
        .body(body)
        .map(|mut built| {
            *built.headers_mut() = headers;
            (built, body_sent)
        })
        .map_err(|_| ConnectError::Failed)
}

struct ConnectionAbort(JoinHandle<()>);

impl Drop for ConnectionAbort {
    fn drop(&mut self) {
        self.0.abort();
    }
}
