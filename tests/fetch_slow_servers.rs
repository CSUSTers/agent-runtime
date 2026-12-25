//! Servers that read what they are sent late or not at all. The broker listens on its socket like
//! the program does.
#![cfg(target_os = "linux")]

#[path = "support/broker.rs"]
mod broker;
#[path = "support/tls.rs"]
mod tls;

use agent_runtime::fetch_protocol::{
    BrokerFrame, ClientFrame, FetchRequestHead, read_broker_frame, write_client_frame,
};
use broker::{Broker, request};
use bytes::Bytes;
use serde_json::{Value, json};
use std::{io::ErrorKind, sync::Arc, time::Duration};
use tempfile::TempDir;
use tls::Authority;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{TcpListener, TcpStream, UnixStream},
    time::{sleep, timeout},
};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_util::either::Either;

/// Shorter than the time limit of a request.
const LONG: Duration = Duration::from_secs(10);
/// More than fits into the buffers between the client and the server.
const LIMIT: &str = "67108864";

const PLAIN: &str = "http://public.example/";
const TLS: &str = "https://10-0-0-1.private.example/";
const TUNNEL: &str = "https://public.example/";

type Server = BufReader<Either<TcpStream, TlsStream<TcpStream>>>;

struct Setup {
    broker: Arc<Broker>,
    listener: TcpListener,
    acceptor: TlsAcceptor,
    directory: TempDir,
}

impl Setup {
    async fn new() -> Self {
        let host = "10-0-0-1.private.example";
        let authority = Authority::new();
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name).to_str().unwrap().to_string();
        std::fs::write(path("ca.pem"), &authority.pem).unwrap();
        let policies = json!({"policies": {"test": {
            "allow_hosts": ["public.example"],
            "allow_connect": true,
            "private_targets": [
                {"host": host, "port": 443, "cidrs": ["10.0.0.0/8"], "ca_file": path("ca.pem")},
            ],
        }}});
        std::fs::write(path("policies.json"), policies.to_string()).unwrap();
        let mut config = broker::config(&[
            ("AGENT_FETCH_SOCKET", &path("socket")),
            ("AGENT_FETCH_POLICY_FILE", &path("policies.json")),
            ("AGENT_FETCH_REQUEST_BODY_MAX_BYTES", LIMIT),
        ]);
        config.peer_uid = unsafe { libc::geteuid() };
        config.peer_gid = unsafe { libc::getegid() };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let broker = Broker::new(config, [])
            .with_policy("test")
            .with_local_server(listener.local_addr().unwrap());
        let broker = Arc::new(broker);
        let served = Arc::clone(&broker);
        tokio::spawn(async move { served.broker.serve().await.unwrap() });
        Self {
            broker,
            listener,
            acceptor: authority.acceptor(&[host]),
            directory,
        }
    }

    /// Starts a request and returns both ends. Nothing of the body has been sent.
    async fn start(&self, url: &str, body_bytes: Option<usize>) -> (UnixStream, Server) {
        let mut client = timeout(LONG, async {
            loop {
                match UnixStream::connect(self.directory.path().join("socket")).await {
                    Ok(client) => return client,
                    Err(_) => sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("the broker does not listen");
        let method = if url == TUNNEL { "CONNECT" } else { "POST" };
        let head = FetchRequestHead {
            declared_body_bytes: body_bytes
                .filter(|_| url != TUNNEL)
                .map(|bytes| bytes as u64),
            ..request(method, url)
        };
        self.broker.send_over(&mut client, head).await;
        assert_eq!(
            read_broker_frame(&mut client).await.unwrap(),
            BrokerFrame::Continue
        );
        let (server, _) = self.listener.accept().await.unwrap();
        let server = match url {
            TLS => Either::Right(self.acceptor.accept(server).await.unwrap()),
            _ => Either::Left(server),
        };
        let mut server = BufReader::new(server);
        if url != TUNNEL {
            let mut line = String::new();
            while line != "\r\n" {
                line.clear();
                server.read_line(&mut line).await.unwrap();
            }
        }
        (client, server)
    }

    /// The last record about the request that has just ended.
    async fn completion(&self) -> Value {
        timeout(LONG, async {
            loop {
                let mut records = std::mem::take(&mut *self.broker.audit.lock().unwrap());
                match records.pop() {
                    Some(record) if record["event"] == "completion" => return record,
                    _ => sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("the request has not ended")
    }
}

fn chunk(bytes: &[u8]) -> ClientFrame {
    ClientFrame::BodyChunk(Bytes::copy_from_slice(bytes))
}

#[tokio::test]
async fn a_request_ends_with_its_client_although_the_server_reads_nothing() {
    let setup = Setup::new().await;
    for url in [PLAIN, TLS, TUNNEL] {
        let (mut client, mut server) = setup.start(url, None).await;
        let part = chunk(&[b'x'; 60_000]);
        let blocked = Duration::from_millis(300);
        while let Ok(sent) = timeout(blocked, write_client_frame(&mut client, &part)).await {
            sent.unwrap();
        }
        drop(client);

        let completion = setup.completion().await;
        assert_eq!(
            completion["cancellation_reason"], "client_disconnect",
            "{url}"
        );
        // The system does not keep the rest for the server either.
        let end = server.read_to_end(&mut Vec::new()).await;
        assert_eq!(end.unwrap_err().kind(), ErrorKind::ConnectionReset, "{url}");
    }
}

#[tokio::test]
async fn a_server_that_reads_late_gets_everything_and_so_does_the_client() {
    let setup = Setup::new().await;
    let body = (0..5_000_000).map(|index| (index % 251) as u8);
    let body = body.collect::<Vec<_>>();
    for url in [PLAIN, TLS, TUNNEL] {
        let (mut client, mut server) = setup.start(url, Some(body.len())).await;
        let echo = async {
            sleep(Duration::from_millis(300)).await;
            let mut received = vec![0; body.len()];
            server.read_exact(&mut received).await.unwrap();
            if url == TUNNEL {
                // The client has closed its side only.
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
            } else {
                let head = b"HTTP/1.1 200 OK\r\n\r\n";
                server.write_all(head).await.unwrap();
            }
            server.write_all(&received).await.unwrap();
            server.shutdown().await.unwrap();
        };
        let ((), (status, answer)) = tokio::join!(echo, exchange(&mut client, &body));
        assert_eq!(status, 200, "{url}");
        assert!(answer == body, "{url}: {} bytes", answer.len());

        let completion = setup.completion().await;
        assert_eq!(completion["request_body_bytes"], body.len(), "{url}");
        assert_eq!(completion["cancellation_reason"], Value::Null, "{url}");
        assert_eq!(completion["rejection_reason"], Value::Null, "{url}");
    }
}

#[tokio::test]
async fn an_answer_before_the_end_of_the_upload_reaches_the_client() {
    let setup = Setup::new().await;
    let body = vec![b'x'; 5_000_000];
    for url in [PLAIN, TLS] {
        let (mut client, mut server) = setup.start(url, Some(body.len())).await;
        let refuse = async {
            let answer = b"HTTP/1.1 413 Content Too Large\r\ncontent-length: 5\r\n\r\nlarge";
            server.write_all(answer).await.unwrap();
            server.flush().await.unwrap();
            // The broker may close the connection as soon as it has the answer.
            let _ = tokio::io::copy(&mut server, &mut tokio::io::sink()).await;
        };
        let ((), (status, answer)) = tokio::join!(refuse, exchange(&mut client, &body));
        assert_eq!(status, 413, "{url}");
        assert_eq!(answer, b"large", "{url}");
    }
}

#[tokio::test]
async fn a_canceled_request_stays_one_when_the_connection_closes() {
    let setup = Setup::new().await;
    let (mut client, _server) = setup.start(PLAIN, None).await;
    write_client_frame(&mut client, &ClientFrame::Cancel)
        .await
        .unwrap();
    drop(client);
    let completion = setup.completion().await;
    assert_eq!(completion["cancellation_reason"], "client_cancel");
}

/// Sends the whole body and then reads the whole response.
async fn exchange(client: &mut UnixStream, body: &[u8]) -> (u16, Vec<u8>) {
    for part in body.chunks(60_000) {
        write_client_frame(client, &chunk(part)).await.unwrap();
    }
    write_client_frame(client, &ClientFrame::BodyEnd)
        .await
        .unwrap();
    let head = match read_broker_frame(client).await.unwrap() {
        BrokerFrame::ResponseHead(head) => head,
        frame => panic!("unexpected frame: {frame:?}"),
    };
    let mut body = Vec::new();
    loop {
        match read_broker_frame(client).await.unwrap() {
            BrokerFrame::ResponseChunk(chunk) => body.extend_from_slice(&chunk),
            BrokerFrame::ResponseEnd(_) => return (head.status, body),
            frame => panic!("unexpected frame: {frame:?}"),
        }
    }
}
