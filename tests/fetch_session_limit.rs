#[path = "support/broker.rs"]
mod broker;

use agent_runtime::fetch_protocol::{
    BrokerFrame, ClientFrame, ErrorCode, read_broker_frame, write_client_frame,
};
use broker::{Broker, config, request, response};

const URL: &str = "https://public.example/";

#[tokio::test]
async fn a_full_broker_turns_new_requests_away_and_finishes_the_others() {
    let broker = Broker::new(
        config(&[("AGENT_FETCH_MAX_SESSIONS", "1")]),
        [response(200, &[], b"first"), response(200, &[], b"third")],
    );
    let mut upload = request("POST", URL);
    upload.declared_body_bytes = None;
    let (mut first, session) = broker.send(upload, 1024).await;
    assert_eq!(
        read_broker_frame(&mut first).await.unwrap(),
        BrokerFrame::Continue
    );

    let (mut second, rejected) = broker.send(request("GET", URL), 1024).await;
    let BrokerFrame::Error(error) = read_broker_frame(&mut second).await.unwrap() else {
        panic!("the second request was accepted");
    };
    assert_eq!(error.code, ErrorCode::Quota);
    assert!(error.message.contains("try again later"), "{error:?}");
    rejected.await.unwrap();

    write_client_frame(&mut first, &ClientFrame::BodyEnd)
        .await
        .unwrap();
    while !matches!(
        read_broker_frame(&mut first).await.unwrap(),
        BrokerFrame::ResponseEnd(_)
    ) {}
    session.await.unwrap();
    let (_, body) = broker.fetch(request("GET", URL)).await.unwrap();
    assert_eq!(body, b"third");
}
