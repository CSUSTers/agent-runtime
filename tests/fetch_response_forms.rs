#[path = "support/broker.rs"]
mod broker;

use agent_runtime::{fetch_broker::ConnectError, fetch_protocol::ErrorCode};
use broker::{Broker, config, request, response};
use bytes::Bytes;
use flate2::{Compression, write::GzEncoder};
use std::io::Write as _;

type Headers<'a> = &'a [(&'a str, &'a [u8])];
type Response = (Vec<(String, String)>, Vec<u8>);

async fn fetch(
    method: &str,
    status: u16,
    headers: Headers<'_>,
    body: &[u8],
) -> Result<Response, ErrorCode> {
    let broker = Broker::new(config(&[]), [response(status, headers, body)]);
    let (head, body) = broker
        .fetch(request(method, "https://public.example/"))
        .await?;
    assert_eq!(head.status, status);
    Ok((head.headers, body))
}

fn values<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .collect()
}

fn gzip(plain: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(plain).unwrap();
    encoder.finish().unwrap()
}

#[tokio::test]
async fn header_values_that_are_not_ascii_do_not_fail_the_request() {
    let utf8 = "attachment; filename=\"\u{62a5}\u{544a}.pdf\"";
    let (headers, body) = fetch(
        "GET",
        200,
        &[
            ("content-disposition", utf8.as_bytes()),
            ("x-gbk", b"\xb1\xa8\xb8\xe6.pdf"),
        ],
        b"body",
    )
    .await
    .unwrap();
    assert_eq!(values(&headers, "content-disposition"), [utf8]);
    let gbk = values(&headers, "x-gbk")[0];
    assert!(gbk.contains('\u{fffd}') && gbk.ends_with(".pdf"), "{gbk}");
    assert_eq!(body, b"body");
}

#[tokio::test]
async fn an_empty_body_may_have_any_encoding() {
    for encoding in ["gzip", "deflate", "br", "zstd"] {
        for (method, status) in [("HEAD", 200), ("GET", 200), ("GET", 204), ("GET", 304)] {
            let (_, body) = fetch(
                method,
                status,
                &[("content-encoding", encoding.as_bytes())],
                b"",
            )
            .await
            .unwrap_or_else(|code| panic!("{method} {status} {encoding}: {code:?}"));
            assert!(body.is_empty());
        }
    }
}

#[tokio::test]
async fn head_keeps_the_headers_that_describe_the_body() {
    let headers: Headers = &[
        ("content-length", b"1234"),
        ("content-encoding", b"gzip"),
        ("connection", b"close"),
    ];
    let (head, _) = fetch("HEAD", 200, headers, b"").await.unwrap();
    assert_eq!(values(&head, "content-length"), ["1234"]);
    assert_eq!(values(&head, "content-encoding"), ["gzip"]);
    assert!(values(&head, "connection").is_empty());

    let (get, body) = fetch("GET", 200, headers, &gzip(b"plain")).await.unwrap();
    assert!(values(&get, "content-length").is_empty());
    assert!(values(&get, "content-encoding").is_empty());
    assert_eq!(body, b"plain");
}

#[tokio::test]
async fn every_way_to_announce_gzip_is_decoded() {
    let compressed = gzip(b"plain");
    let cases: [Headers; 5] = [
        &[("content-encoding", b"x-gzip")],
        &[("content-encoding", b"GZIP")],
        &[("content-encoding", b"gzip, identity")],
        &[("content-encoding", b"identity ,gzip,")],
        &[
            ("content-encoding", b"identity"),
            ("content-encoding", b"gzip"),
        ],
    ];
    for headers in cases {
        let (head, body) = fetch("GET", 200, headers, &compressed).await.unwrap();
        assert_eq!(body, b"plain", "{headers:?}");
        assert!(values(&head, "content-encoding").is_empty());
    }
}

#[tokio::test]
async fn other_encodings_reach_the_client_unchanged() {
    let cases: [(Headers, &[&str]); 3] = [
        (&[("content-encoding", b"zstd")], &["zstd"]),
        (&[("content-encoding", b"gzip, br")], &["gzip, br"]),
        (
            &[("content-encoding", b"gzip"), ("content-encoding", b"gzip")],
            &["gzip", "gzip"],
        ),
    ];
    for (headers, expected) in cases {
        let (head, body) = fetch("GET", 200, headers, b"\x28\xb5raw").await.unwrap();
        assert_eq!(body, b"\x28\xb5raw");
        assert_eq!(values(&head, "content-encoding"), expected);
    }
}

#[tokio::test]
async fn all_members_of_a_gzip_body_are_decoded() {
    let body = [gzip(b"first "), gzip(b""), gzip(b"second")].concat();
    let (_, decoded) = fetch("GET", 200, &[("content-encoding", b"gzip")], &body)
        .await
        .unwrap();
    assert_eq!(decoded, b"first second");
}

#[tokio::test]
async fn a_compressed_body_that_breaks_off_is_an_error() {
    let compressed = gzip(&[7; 100_000]);
    let encoding: Headers = &[("content-encoding", b"gzip")];
    let half = &compressed[..compressed.len() / 2];
    let result = fetch("GET", 200, encoding, half).await;
    assert_eq!(result.unwrap_err(), ErrorCode::Network);

    let mut broken = response(200, encoding, b"");
    broken.body = Box::pin(futures_util::stream::iter([
        Err(ConnectError::Failed),
        Ok(Bytes::from(compressed)),
    ]));
    let broker = Broker::new(config(&[]), [broken]);
    let result = broker
        .fetch(request("GET", "https://public.example/"))
        .await;
    assert_eq!(result.unwrap_err(), ErrorCode::Network);
}

#[tokio::test]
async fn highly_compressed_content_is_limited_by_its_size_alone() {
    let plain = vec![b'x'; 2_000_000];
    let compressed = gzip(&plain);
    assert!(compressed.len() * 100 < plain.len());
    let encoding: Headers = &[("content-encoding", b"gzip")];
    let (_, body) = fetch("GET", 200, encoding, &compressed).await.unwrap();
    assert_eq!(body, plain);

    let broker = Broker::new(
        config(&[("AGENT_FETCH_RESPONSE_DECODED_MAX_BYTES", "1999999")]),
        [response(200, encoding, &compressed)],
    );
    let result = broker
        .fetch(request("GET", "https://public.example/"))
        .await;
    assert_eq!(result.unwrap_err(), ErrorCode::Policy);
}

#[tokio::test]
async fn cookies_of_a_response_are_visible() {
    let (headers, _) = fetch(
        "GET",
        200,
        &[("set-cookie", b"a=1; HttpOnly"), ("set-cookie", b"b=2")],
        b"",
    )
    .await
    .unwrap();
    assert_eq!(values(&headers, "set-cookie"), ["a=1; HttpOnly", "b=2"]);
}

#[tokio::test]
async fn a_head_that_does_not_fit_into_a_frame_is_refused_by_policy() {
    // A quote takes two bytes in JSON, and a byte that is no UTF-8 is replaced by three.
    for value in [vec![b'"'; 30 * 1024], vec![0xff; 20 * 1024]] {
        let result = fetch("GET", 200, &[("x-large", &value)], b"").await;
        assert_eq!(result.unwrap_err(), ErrorCode::Policy);
    }
}

#[tokio::test]
async fn a_status_that_is_no_redirect_ends_the_request_even_with_a_location() {
    for status in [300, 304, 305] {
        let answer = response(status, &[("location", b"https://other.example/")], b"");
        let broker = Broker::new(config(&[]), [answer]);
        let (head, _) = broker
            .fetch(request("GET", "https://public.example/"))
            .await
            .unwrap_or_else(|code| panic!("{status}: {code:?}"));
        assert_eq!(head.status, status);
        assert!(
            head.headers
                .iter()
                .any(|(name, value)| name == "location" && value == "https://other.example/")
        );
        assert_eq!(broker.requests.lock().unwrap().len(), 1);
    }
}
