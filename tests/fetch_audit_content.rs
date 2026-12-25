//! What the audit says about where a command has been.

#[path = "support/broker.rs"]
mod broker;

use agent_runtime::fetch_protocol::{
    BrokerFrame, ClientFrame, ErrorCode, read_broker_frame, write_client_frame,
};
use broker::{Broker, config, request, response};
use bytes::Bytes;
use serde_json::{Value, json};

/// The completion record of the only request.
fn completion(broker: &Broker) -> Value {
    let audit = broker.audit.lock().unwrap();
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[0]["event"], "start");
    assert_eq!(audit[1]["event"], "completion");
    audit[1].clone()
}

#[tokio::test]
async fn a_redirect_to_another_host_is_recorded_with_both_hosts() {
    let location = b"https://other.example/secret-path?token=secret";
    let broker = Broker::new(
        config(&[]),
        [
            response(302, &[("location", location)], b""),
            response(200, &[], b"done"),
        ],
    );
    let result = broker
        .fetch(request("GET", "https://public.example/"))
        .await;
    assert_eq!(result.unwrap().1, b"done");

    let record = completion(&broker);
    assert_eq!(record["final_origin"], "https://other.example");
    assert_eq!(record["connected_ip"], "8.8.8.8");
    assert_eq!(
        record["redirect_chain"],
        json!([{
            "normalized_origin": "https://public.example",
            "approved_ip": "8.8.8.8",
            "connected_ip": "8.8.8.8",
        }])
    );
    assert!(!format!("{:?}", broker.audit).contains("secret"));
}

#[tokio::test]
async fn a_rejected_redirect_is_recorded_with_its_target() {
    for (location, origin, detail) in [
        (
            "http://other.example/",
            "http://other.example",
            "HTTPS redirects may not downgrade to HTTP",
        ),
        (
            "https://10.0.0.1:8443/",
            "https://10.0.0.1:8443",
            "target resolves to a restricted address",
        ),
    ] {
        let redirect = response(301, &[("location", location.as_bytes())], b"");
        let broker = Broker::new(config(&[]), [redirect]);
        let result = broker
            .fetch(request("GET", "https://public.example/"))
            .await;
        assert_eq!(result.unwrap_err(), ErrorCode::Policy);

        let record = completion(&broker);
        assert_eq!(record["status"], 301);
        assert_eq!(record["final_origin"], origin);
        assert_eq!(record["approved_ip"], Value::Null);
        assert_eq!(record["connected_ip"], Value::Null);
        assert_eq!(record["rejection_reason"], "policy");
        assert_eq!(record["rejection_detail"], detail);
        assert_eq!(record["redirect_chain"][0]["connected_ip"], "8.8.8.8");
    }
}

#[tokio::test]
async fn a_request_that_never_reaches_the_network_is_recorded() {
    let broker = Broker::new(config(&[]), []);
    let url = "https://user:password@public.example/private";
    let result = broker.fetch(request("GET", url)).await;
    assert_eq!(result.unwrap_err(), ErrorCode::Policy);
    let record = completion(&broker);
    assert_eq!(record["normalized_origin"], "https://public.example");
    assert_eq!(record["final_origin"], Value::Null);
    assert_eq!(record["rejection_reason"], "policy");
    assert_eq!(
        record["rejection_detail"],
        "URL user information is not allowed"
    );
    assert!(!format!("{:?}", broker.audit).contains("password"));

    let broker = Broker::new(
        config(&[("AGENT_FETCH_MAX_REQUESTS", "1")]),
        [response(200, &[], b"")],
    );
    let url = "https://public.example/";
    broker.fetch(request("GET", url)).await.unwrap();
    let result = broker.fetch(request("GET", url)).await;
    assert_eq!(result.unwrap_err(), ErrorCode::Quota);
    let audit = broker.audit.lock().unwrap();
    assert_eq!(audit.len(), 4);
    assert_eq!(audit[3]["rejection_reason"], "quota");
    assert_eq!(
        audit[3]["rejection_detail"],
        "the command has used all of its 1 fetch requests"
    );
}

#[tokio::test]
async fn only_the_bytes_that_the_upstream_has_taken_are_recorded() {
    let broker = Broker::new(config(&[]), [response(200, &[], b"early")]);
    let broker = broker.without_reading_the_body();
    let mut head = request("POST", "https://public.example/");
    head.declared_body_bytes = Some(8);
    let (mut client, session) = broker.send(head, 1024).await;
    assert_eq!(
        read_broker_frame(&mut client).await.unwrap(),
        BrokerFrame::Continue
    );
    let chunk = ClientFrame::BodyChunk(Bytes::from_static(b"complete"));
    write_client_frame(&mut client, &chunk).await.unwrap();
    write_client_frame(&mut client, &ClientFrame::BodyEnd)
        .await
        .unwrap();
    while !matches!(
        read_broker_frame(&mut client).await.unwrap(),
        BrokerFrame::ResponseEnd(_)
    ) {}
    session.await.unwrap();
    assert_eq!(completion(&broker)["request_body_bytes"], 0);
}
