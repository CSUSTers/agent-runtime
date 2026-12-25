use agent_runtime::serve::{ConnectionLimits, serve};
use axum::{Router, routing::get};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    task::JoinHandle,
    time::timeout,
};

const LIMIT: Duration = Duration::from_secs(5);

async fn start(
    max_connections: usize,
    header_timeout: Duration,
) -> (SocketAddr, oneshot::Sender<()>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/", get(|| async { "hello" })).route(
        "/slow",
        get(|| async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            "slow"
        }),
    );
    let limits = ConnectionLimits {
        max_connections,
        header_timeout,
        write_timeout: LIMIT,
    };
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(serve(listener, app, limits, async {
        let _ = stopped.await;
    }));
    (addr, stop, server)
}

async fn request(stream: &mut TcpStream, path: &str) {
    let request = format!("GET {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
}

async fn read_all(stream: &mut TcpStream) -> String {
    let mut response = String::new();
    timeout(LIMIT, stream.read_to_string(&mut response))
        .await
        .expect("the server must close the connection")
        .unwrap();
    response
}

#[tokio::test]
async fn silent_connections_are_closed_and_do_not_lock_out_others() {
    let (addr, _stop, _server) = start(2, Duration::from_millis(200)).await;
    let mut silent = TcpStream::connect(addr).await.unwrap();
    let mut partial = TcpStream::connect(addr).await.unwrap();
    partial.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();

    // Both places are taken, so this client is served after the timeout.
    let mut client = TcpStream::connect(addr).await.unwrap();
    request(&mut client, "/").await;
    assert!(read_all(&mut client).await.ends_with("hello"));
    read_all(&mut silent).await;
    read_all(&mut partial).await;
}

#[tokio::test]
async fn request_beyond_the_connection_limit_waits() {
    let (addr, _stop, _server) = start(1, LIMIT * 2).await;
    let mut first = TcpStream::connect(addr).await.unwrap();
    request(&mut first, "/slow").await;
    let mut second = TcpStream::connect(addr).await.unwrap();
    request(&mut second, "/").await;

    let mut byte = [0];
    let early = timeout(Duration::from_millis(100), second.read(&mut byte)).await;
    assert!(early.is_err());
    assert!(read_all(&mut first).await.ends_with("slow"));
    assert!(read_all(&mut second).await.ends_with("hello"));
}

#[tokio::test]
async fn request_header_can_have_96_kib() {
    const MAX_BYTES: usize = 96 * 1024;

    fn request_with_header(bytes: usize) -> String {
        let start = "GET / HTTP/1.1\r\nhost: test\r\nconnection: close\r\nlong: ";
        let end = "\r\n\r\n";
        let value = "x".repeat(bytes - start.len() - end.len());
        format!("{start}{value}{end}")
    }

    let (addr, _stop, _server) = start(10, LIMIT * 2).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let request = request_with_header(MAX_BYTES);
    client.write_all(request.as_bytes()).await.unwrap();
    assert!(read_all(&mut client).await.ends_with("hello"));

    // The server does not wait for the rest of this header.
    let mut client = TcpStream::connect(addr).await.unwrap();
    let longer = request_with_header(MAX_BYTES + 1);
    let part = &longer.as_bytes()[..MAX_BYTES];
    client.write_all(part).await.unwrap();
    assert!(read_all(&mut client).await.starts_with("HTTP/1.1 431 "));

    let mut client = TcpStream::connect(addr).await.unwrap();
    let long_path = format!("GET /{} HTTP/1.1\r\n\r\n", "x".repeat(65_534));
    client.write_all(long_path.as_bytes()).await.unwrap();
    assert!(read_all(&mut client).await.starts_with("HTTP/1.1 414 "));
}

#[tokio::test]
async fn shutdown_finishes_requests_and_closes_idle_connections() {
    let (addr, stop, server) = start(10, LIMIT * 2).await;
    let mut idle = TcpStream::connect(addr).await.unwrap();
    let mut busy = TcpStream::connect(addr).await.unwrap();
    request(&mut busy, "/slow").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    stop.send(()).unwrap();

    assert!(read_all(&mut busy).await.ends_with("slow"));
    read_all(&mut idle).await;
    timeout(LIMIT, server).await.unwrap().unwrap();
    assert!(TcpStream::connect(addr).await.is_err());
}
