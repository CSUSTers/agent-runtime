use super::{
    BodyStream, ConnectError, PinnedConnector as _, PinnedHttpClient, ReviewedRequest,
    UpstreamResponse, body_channel,
};
#[cfg(target_os = "linux")]
use super::{UpstreamStream, http::RECEIVE_BUFFER_BYTES};
use crate::fetch_policy::{ApprovedTarget, ReviewedTarget, TargetHost};
use bytes::Bytes;
use http::{HeaderMap, Method};
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{sleep, timeout},
};

const LONG: Duration = Duration::from_secs(10);
const OK: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";

async fn listener() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    (listener, address)
}

async fn send(
    client: &PinnedHttpClient,
    method: Method,
    addresses: Vec<SocketAddr>,
    body: BodyStream,
) -> Result<UpstreamResponse, ConnectError> {
    send_recorded(client, method, addresses, body, Arc::default()).await
}

fn reviewed() -> ReviewedTarget {
    ReviewedTarget {
        url: "http://upstream.example/".parse().unwrap(),
        host: TargetHost::Name("upstream.example".to_string()),
        port: 80,
    }
}

async fn send_recorded(
    client: &PinnedHttpClient,
    method: Method,
    addresses: Vec<SocketAddr>,
    body: BodyStream,
    connected: Arc<Mutex<Option<IpAddr>>>,
) -> Result<UpstreamResponse, ConnectError> {
    let reviewed = reviewed();
    let request = ReviewedRequest {
        method,
        target: reviewed.clone(),
        headers: HeaderMap::new(),
    };
    client
        .execute(
            request,
            ApprovedTarget {
                reviewed,
                addresses,
                connected,
                tls: None,
            },
            body,
        )
        .await
}

async fn read_until(stream: &mut TcpStream, end: &[u8]) -> Vec<u8> {
    let mut received = Vec::new();
    let mut buffer = [0; 4096];
    while !received.ends_with(end) {
        let count = stream.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0, "{}", String::from_utf8_lossy(&received));
        received.extend_from_slice(&buffer[..count]);
    }
    received
}

fn answer_after(listener: TcpListener, end: &'static [u8]) -> JoinHandle<Vec<u8>> {
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let received = read_until(&mut stream, end).await;
        stream.write_all(OK).await.unwrap();
        received
    })
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_receive_buffer_of_a_connection_is_limited_if_the_system_allows_it() {
    let (_listener, address) = listener().await;
    let target = ApprovedTarget {
        reviewed: reviewed(),
        addresses: vec![address],
        connected: Arc::default(),
        tls: None,
    };
    let client = PinnedHttpClient::new(LONG, LONG);
    let UpstreamStream::Left(stream) = client.connect(target).await.unwrap() else {
        panic!("this connection needs no TLS");
    };

    let buffer = rustix::net::sockopt::socket_recv_buffer_size(&stream).unwrap();
    // Older kernels allow less. Then the buffer grows by itself.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(RECEIVE_BUFFER_BYTES).unwrap();
    let allowed = socket.recv_buffer_size().unwrap() as usize;
    // Linux reports twice the size that was set.
    let limit = 2 * RECEIVE_BUFFER_BYTES as usize;
    assert_eq!(buffer == limit, allowed == limit, "{buffer} {allowed}");
}

#[tokio::test]
async fn the_request_announces_the_length_of_its_body() {
    let client = PinnedHttpClient::new(LONG, LONG);
    let length = Some("content-length: 5");
    let zero = Some("content-length: 0");
    let chunked = Some("transfer-encoding: chunked");
    for (method, declared, expected) in [
        (Method::POST, Some(5), length),
        (Method::GET, Some(5), length),
        (Method::DELETE, Some(5), length),
        (Method::POST, None, chunked),
        (Method::GET, None, chunked),
        (Method::DELETE, None, chunked),
        (Method::POST, Some(0), zero),
        (Method::PUT, Some(0), zero),
        (Method::PATCH, Some(0), zero),
        (Method::GET, Some(0), None),
        (Method::HEAD, Some(0), None),
        (Method::DELETE, Some(0), None),
    ] {
        let case = format!("{method} {declared:?}");
        let (listener, address) = listener().await;
        let (end, expected_body): (&[u8], &[u8]) = match declared {
            Some(0) => (b"\r\n\r\n", b""),
            Some(_) => (b"hello", b"hello"),
            None => (b"0\r\n\r\n", b"5\r\nhello\r\n0\r\n\r\n"),
        };
        let server = answer_after(listener, end);
        let (sender, body) = body_channel(declared, Arc::default());
        if declared != Some(0) {
            sender.send(Bytes::from_static(b"hello")).await.unwrap();
        }
        sender.finish();
        let response = send(&client, method, vec![address], body).await;
        assert!(response.is_ok(), "{case}: {response:?}");
        let received = server.await.unwrap();
        let split = received.windows(4).position(|end| end == b"\r\n\r\n");
        let (head, body) = received.split_at(split.unwrap() + 4);
        let head = String::from_utf8(head.to_vec()).unwrap();
        let framing = head
            .lines()
            .filter(|line| line.starts_with("content-length") || line.starts_with("transfer-"))
            .collect::<Vec<_>>();
        assert_eq!(framing, Vec::from_iter(expected), "{case}");
        assert_eq!(body, expected_body, "{case}");
    }
}

#[tokio::test]
async fn an_interrupted_upload_never_looks_complete_to_the_upstream() {
    let client = PinnedHttpClient::new(LONG, LONG);
    for declared in [None, Some(10)] {
        let (listener, address) = listener().await;
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut received = Vec::new();
            let _ = stream.read_to_end(&mut received).await;
            received
        });
        let (sender, body) = body_channel(declared, Arc::default());
        let request = send(&client, Method::POST, vec![address], body);
        let upload = async {
            sender.send(Bytes::from_static(b"half")).await.unwrap();
            sleep(Duration::from_millis(50)).await;
            drop(sender);
        };
        let (response, ()) = tokio::join!(request, upload);
        assert!(response.is_err(), "{declared:?}: {response:?}");
        let received = timeout(LONG, server).await.unwrap().unwrap();
        assert!(received.windows(4).any(|part| part == b"half"));
        assert!(
            !received.ends_with(b"0\r\n\r\n"),
            "{declared:?}: {}",
            String::from_utf8_lossy(&received)
        );
    }
}

#[tokio::test]
async fn the_first_byte_timeout_starts_when_the_body_is_sent() {
    let client = PinnedHttpClient::new(LONG, Duration::from_millis(300));
    for declared in [None, Some(6)] {
        let (listener, address) = listener().await;
        let server = answer_after(
            listener,
            if declared.is_some() {
                b"xxxxxx"
            } else {
                b"0\r\n\r\n"
            },
        );
        let (sender, body) = body_channel(declared, Arc::default());
        let request = send(&client, Method::POST, vec![address], body);
        let upload = async {
            for _ in 0..6 {
                sleep(Duration::from_millis(100)).await;
                sender.send(Bytes::from_static(b"x")).await.unwrap();
            }
            sender.finish();
        };
        let (response, ()) = tokio::join!(request, upload);
        assert!(response.is_ok(), "{declared:?}: {response:?}");
        server.await.unwrap();
    }
}

#[tokio::test]
async fn a_silent_upstream_runs_into_the_first_byte_timeout() {
    let client = PinnedHttpClient::new(LONG, Duration::from_millis(100));
    for declared in [None, Some(1), Some(0)] {
        let (listener, address) = listener().await;
        let (sender, body) = body_channel(declared, Arc::default());
        if declared != Some(0) {
            sender.send(Bytes::from_static(b"x")).await.unwrap();
        }
        sender.finish();
        let response = timeout(LONG, send(&client, Method::POST, vec![address], body)).await;
        assert_eq!(
            response.unwrap().unwrap_err(),
            ConnectError::Timeout,
            "{declared:?}"
        );
        drop(listener);
    }
}

/// Linux drops new connections while the accept queue is full, like an address nobody answers at.
#[cfg(target_os = "linux")]
async fn unresponsive_address() -> (SocketAddr, TcpListener, Vec<TcpStream>) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket
        .bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .unwrap();
    let listener = socket.listen(1).unwrap();
    let address = listener.local_addr().unwrap();
    let mut queued = Vec::new();
    while let Ok(stream) = timeout(Duration::from_millis(100), TcpStream::connect(address)).await {
        queued.push(stream.unwrap());
    }
    (address, listener, queued)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_unresponsive_address_leaves_time_for_the_next_one() {
    let (dead, _full, _queued) = unresponsive_address().await;
    let (listener, alive) = listener().await;
    let server = answer_after(listener, b"\r\n\r\n");
    let client = PinnedHttpClient::new(Duration::from_secs(2), LONG);
    let response = send(&client, Method::GET, vec![dead, alive], BodyStream::empty()).await;
    assert!(response.is_ok(), "{response:?}");
    server.await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn unresponsive_addresses_together_take_no_longer_than_the_connect_timeout() {
    let (first, _full, _queued) = unresponsive_address().await;
    let (second, _also_full, _also_queued) = unresponsive_address().await;
    let client = PinnedHttpClient::new(Duration::from_millis(600), LONG);
    let started = std::time::Instant::now();
    let response = send(
        &client,
        Method::GET,
        vec![first, second, first, second],
        BodyStream::empty(),
    )
    .await;
    assert_eq!(response.unwrap_err(), ConnectError::Timeout);
    assert!(started.elapsed() >= Duration::from_millis(600));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_connected_address_is_known_before_the_response() {
    let refusing = TcpListener::bind("127.0.0.2:0").await.unwrap();
    let refused = refusing.local_addr().unwrap();
    drop(refusing);
    let (_silent, alive) = listener().await;
    let client = PinnedHttpClient::new(LONG, Duration::from_millis(100));
    let connected = Arc::default();
    let response = send_recorded(
        &client,
        Method::GET,
        vec![refused, alive],
        BodyStream::empty(),
        Arc::clone(&connected),
    )
    .await;
    assert_eq!(response.unwrap_err(), ConnectError::Timeout);
    assert_eq!(*connected.lock().unwrap(), Some(alive.ip()));
}
