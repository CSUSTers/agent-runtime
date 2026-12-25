#[path = "support/broker.rs"]
mod broker;
#[cfg(target_os = "linux")]
#[path = "support/proxy.rs"]
mod proxy;

use agent_runtime::fetch_protocol::{
    BrokerFrame, ClientFrame, read_broker_frame, write_client_frame,
};
use broker::{Broker, config, request, response};
use std::time::Duration;
use tokio::{io::AsyncReadExt as _, time::timeout};

const LONG: Duration = Duration::from_secs(10);

#[tokio::test]
async fn a_client_that_stops_reading_ends_the_broker_session() {
    let value = vec![b'x'; 16 * 1024];
    let broker = Broker::new(
        config(&[("AGENT_FETCH_TOTAL_TIMEOUT_MS", "200")]),
        [response(200, &[("x-large", &value)], b"")],
    );
    // The response head is larger than the buffer of the connection.
    let (mut client, session) = broker
        .send(request("GET", "https://public.example/"), 256)
        .await;
    assert!(matches!(
        read_broker_frame(&mut client).await.unwrap(),
        BrokerFrame::Continue
    ));
    write_client_frame(&mut client, &ClientFrame::BodyEnd)
        .await
        .unwrap();

    timeout(LONG, session)
        .await
        .expect("the session waits for the client without a limit")
        .unwrap();
    let mut rest = Vec::new();
    client.read_to_end(&mut rest).await.unwrap();
    assert_eq!(
        rest.len(),
        256,
        "an error frame followed a part of the head"
    );
}

#[cfg(target_os = "linux")]
mod runtime {
    use super::{LONG, proxy::Command};
    use agent_runtime::fetch_protocol::{
        BrokerFrame, ClientFrame, ErrorCode, FETCH_PROTOCOL_VERSION, FetchResponseEnd,
        FetchResponseHead, LocalClientFrame, LocalRuntimeFrame, ProtocolError, read_client_frame,
        read_local_runtime_frame, write_broker_frame, write_local_client_frame,
    };
    use bytes::Bytes;
    use std::time::{Duration, Instant};
    use tokio::{
        net::UnixStream,
        time::{sleep, timeout},
    };

    const CHUNKS: usize = 64;

    /// Sends a response of 4 MiB, more than the sockets hold. Fails if the runtime gives up.
    async fn respond(broker: &mut UnixStream) -> Result<(), ProtocolError> {
        write_broker_frame(broker, &BrokerFrame::Continue).await?;
        assert!(matches!(
            read_client_frame(broker).await?,
            ClientFrame::BodyEnd
        ));
        let head = BrokerFrame::ResponseHead(FetchResponseHead {
            protocol_version: FETCH_PROTOCOL_VERSION,
            status: 200,
            reason: "OK".to_string(),
            headers: Vec::new(),
        });
        write_broker_frame(broker, &head).await?;
        let chunk = Bytes::from(vec![b'x'; 64 * 1024]);
        for _ in 0..CHUNKS {
            write_broker_frame(broker, &BrokerFrame::ResponseChunk(chunk.clone())).await?;
        }
        let end = BrokerFrame::ResponseEnd(FetchResponseEnd {
            protocol_version: FETCH_PROTOCOL_VERSION,
            body_bytes: (CHUNKS * chunk.len()) as u64,
        });
        write_broker_frame(broker, &end).await
    }

    async fn start(local: &mut UnixStream) {
        assert_eq!(
            read_local_runtime_frame(local).await.unwrap(),
            LocalRuntimeFrame::Continue
        );
        write_local_client_frame(local, &LocalClientFrame::BodyEnd)
            .await
            .unwrap();
    }

    async fn read_all(local: &mut UnixStream) -> Vec<LocalRuntimeFrame> {
        let mut frames = Vec::new();
        while let Ok(frame) = read_local_runtime_frame(local).await {
            frames.push(frame);
        }
        frames
    }

    #[tokio::test]
    async fn a_reader_that_pauses_gets_the_whole_response() {
        let command = Command::new(2, 20);
        let mut local = command.request(10_000).unwrap();
        let reader = async {
            start(&mut local).await;
            sleep(Duration::from_millis(400)).await;
            read_all(&mut local).await
        };
        let (frames, sent) = timeout(LONG, async {
            tokio::join!(reader, async { respond(&mut command.accept().await).await })
        })
        .await
        .unwrap();
        sent.unwrap();
        assert_eq!(frames.len(), CHUNKS + 2);
        assert!(matches!(
            frames.last(),
            Some(LocalRuntimeFrame::ResponseEnd(_))
        ));
        command.launch.lifecycle.revoke_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn a_reader_that_stops_ends_the_session_at_the_request_timeout() {
        let command = Command::new(2, 20);
        let mut local = command.request(300).unwrap();
        let started = Instant::now();
        let (_, sent) = timeout(LONG, async {
            tokio::join!(start(&mut local), async {
                respond(&mut command.accept().await).await
            })
        })
        .await
        .expect("the session waits for the reader without a limit");
        assert!(sent.is_err());
        assert!(started.elapsed() >= Duration::from_millis(300));

        // The reader finds the start of the response, and no other frame after the cut.
        let frames = read_all(&mut local).await;
        assert!(matches!(
            frames.first(),
            Some(LocalRuntimeFrame::ResponseHead(_))
        ));
        assert!(
            frames[1..]
                .iter()
                .all(|frame| matches!(frame, LocalRuntimeFrame::ResponseChunk(_)))
        );
        command.launch.lifecycle.revoke_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn a_reader_that_stops_does_not_delay_the_end_of_its_command() {
        let command = Command::new(2, 20);
        let other = command.another_launch();
        let mut local = command.request(10_000).unwrap();
        let mut broker = command.accept().await;
        let sent = tokio::spawn(async move { respond(&mut broker).await });
        start(&mut local).await;
        // The session waits for the reader now.
        sleep(Duration::from_millis(100)).await;
        assert!(!sent.is_finished());

        let end = command.launch.lifecycle.revoke_and_wait();
        timeout(Duration::from_secs(1), end)
            .await
            .expect("the command waits for the reader")
            .unwrap();
        assert!(sent.await.unwrap().is_err());

        let _next = command.request_from(&other, 10_000).unwrap();
        timeout(LONG, command.accept()).await.unwrap();
        other.lifecycle.revoke_and_wait().await.unwrap();
    }
    #[tokio::test]
    async fn a_client_that_sends_no_body_ends_the_session_at_the_request_timeout() {
        let command = Command::new(2, 20);
        let mut local = command.request(300).unwrap();
        let mut broker = command.accept().await;
        write_broker_frame(&mut broker, &BrokerFrame::Continue)
            .await
            .unwrap();
        assert_eq!(
            read_local_runtime_frame(&mut local).await.unwrap(),
            LocalRuntimeFrame::Continue
        );
        let frame = timeout(LONG, read_local_runtime_frame(&mut local)).await;
        assert!(matches!(
            frame.unwrap().unwrap(),
            LocalRuntimeFrame::Error(error) if error.code == ErrorCode::Timeout
        ));
        // The session of the broker ends as well.
        let end = timeout(LONG, read_client_frame(&mut broker)).await;
        end.unwrap().unwrap_err();
        command.launch.lifecycle.revoke_and_wait().await.unwrap();
    }

    #[tokio::test]
    async fn a_silent_broker_ends_the_session_at_the_request_timeout() {
        let command = Command::new(2, 20);
        let mut local = command.request(300).unwrap();
        let _broker = command.accept().await;
        let frame = timeout(LONG, read_local_runtime_frame(&mut local)).await;
        assert!(matches!(
            frame.unwrap().unwrap(),
            LocalRuntimeFrame::Error(error) if error.code == ErrorCode::Timeout
        ));
        command.launch.lifecycle.revoke_and_wait().await.unwrap();
    }
}
