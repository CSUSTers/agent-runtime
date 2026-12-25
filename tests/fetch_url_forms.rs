#[path = "support/broker.rs"]
mod broker;

use agent_runtime::{
    fetch_policy::{PolicyCode, TargetHost, TargetPolicy},
    fetch_protocol::ErrorCode,
};
use broker::{Broker, config, request, response};
use std::net::IpAddr;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
};

#[test]
fn every_usual_spelling_of_a_url_is_accepted() {
    let policy = TargetPolicy::new(config(&[]).policy_config());
    for (raw, host, url) in [
        (
            "https://public.example/page#section",
            "public.example",
            "https://public.example/page",
        ),
        (
            "http://public.example:80/",
            "public.example",
            "http://public.example/",
        ),
        (
            "https://public.example:0443/",
            "public.example",
            "https://public.example/",
        ),
        (
            "https://public.example/a b",
            "public.example",
            "https://public.example/a%20b",
        ),
        (
            "https://public.example/\u{4e2d}?q=\u{6587}",
            "public.example",
            "https://public.example/%E4%B8%AD?q=%E6%96%87",
        ),
        (
            "https://public.example/%252e%2Fx%",
            "public.example",
            "https://public.example/%252e%2Fx%",
        ),
        (
            "https:\\\\public.example\\a",
            "public.example",
            "https://public.example/a",
        ),
        (
            "https:///public.example",
            "public.example",
            "https://public.example/",
        ),
        (
            "https://public\u{3002}example/",
            "public.example",
            "https://public.example/",
        ),
        (
            "https://public%2eexample/",
            "public.example",
            "https://public.example/",
        ),
        (
            "https://b\u{fc}cher.example/",
            "xn--bcher-kva.example",
            "https://xn--bcher-kva.example/",
        ),
        (
            "https://my_bucket.example/",
            "my_bucket.example",
            "https://my_bucket.example/",
        ),
        (
            "https://public.example./",
            "public.example.",
            "https://public.example./",
        ),
    ] {
        let target = policy
            .normalize(raw)
            .unwrap_or_else(|error| panic!("{raw}: {error}"));
        assert_eq!(target.host, TargetHost::Name(host.to_string()), "{raw}");
        assert_eq!(target.url.as_str(), url, "{raw}");
    }
}

#[test]
fn every_spelling_of_a_private_address_is_still_refused() {
    let policy = TargetPolicy::new(config(&[]).policy_config());
    for raw in [
        "https://127.1/",
        "https://2130706433/",
        "https://0x7f000001/",
        "https://0177.0.0.1/",
        "https://127.000.000.001/",
        "https://127%2e0.0.1/",
        "https://\u{ff11}27.0.0.1/",
        "https://[2001:0DB8::1]/",
        "https://[2001:0db8:0:0:0:0:0:1]/",
        "https://[::ffff:127.0.0.1]/",
    ] {
        let target = policy.normalize(raw).unwrap();
        let TargetHost::Address(address) = target.host.clone() else {
            panic!("{raw} is not recognized as an address");
        };
        assert_eq!(
            policy
                .review_answers(target, &[address], &[])
                .unwrap_err()
                .code(),
            PolicyCode::RestrictedAddress,
            "{raw}"
        );
    }

    let local = policy.normalize("http://localhost/").unwrap();
    let answer = "127.0.0.1".parse::<IpAddr>().unwrap();
    assert_eq!(
        policy
            .review_answers(local, &[answer], &[])
            .unwrap_err()
            .code(),
        PolicyCode::RestrictedAddress
    );
}

#[tokio::test]
async fn redirects_accept_the_same_spellings_and_drop_the_fragment() {
    for (location, expected) in [
        (&b"next#part"[..], "https://public.example/dir/next"),
        (b"/a b", "https://public.example/a%20b"),
        (b"/%252e", "https://public.example/%252e"),
        ("/\u{4e2d}".as_bytes(), "https://public.example/%E4%B8%AD"),
        (b"/caf\xe9", "https://public.example/caf%E9"),
        (b"//other.example:443/x", "https://other.example/x"),
        (b"HTTPS://Other.example", "https://other.example/"),
    ] {
        let broker = Broker::new(
            config(&[]),
            [
                response(302, &[("location", location)], b""),
                response(200, &[], b"done"),
            ],
        );
        let (_, body) = broker
            .fetch(request("GET", "https://public.example/dir/start"))
            .await
            .unwrap_or_else(|code| panic!("{expected}: {code:?}"));
        assert_eq!(body, b"done");
        let requests = broker.requests.lock().unwrap();
        assert_eq!(requests[1].target.url.as_str(), expected);
    }
}

#[tokio::test]
async fn the_server_gets_the_path_and_the_host_of_the_url() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker = Broker::new(config(&[]), []).with_local_server(listener.local_addr().unwrap());
    for (url, path, host) in [
        ("http://public.example", "/", "public.example"),
        ("http://public.example./a?", "/a?", "public.example."),
        (
            "http://b\u{fc}cher.example:8080/a b%2F?c=1&d#e",
            "/a%20b%2F?c=1&d",
            "xn--bcher-kva.example:8080",
        ),
        ("http://8.8.8.8:80/", "/", "8.8.8.8"),
        ("http://8.8.8.8:8080/", "/", "8.8.8.8:8080"),
        ("http://[2001:4860:0::8888]/", "/", "[2001:4860::8888]"),
        ("http://[2001:4860::8888]:81/", "/", "[2001:4860::8888]:81"),
    ] {
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            stream
                .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(head).unwrap()
        };
        let (result, head) = tokio::join!(broker.fetch(request("GET", url)), server);
        result.unwrap();
        assert!(
            head.starts_with(&format!("GET {path} HTTP/1.1\r\n")),
            "{head}"
        );
        assert!(head.contains(&format!("\r\nhost: {host}\r\n")), "{head}");
    }
}

#[tokio::test]
async fn forwarding_headers_reach_the_upstream() {
    let broker = Broker::new(config(&[]), [response(200, &[], b"")]);
    let mut head = request("GET", "https://public.example/");
    let names = [
        "forwarded",
        "via",
        "x-real-ip",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-forwarded-proto",
    ];
    head.headers = names.map(|name| (name.to_string(), "v".to_string())).into();
    broker.fetch(head).await.unwrap();
    let requests = broker.requests.lock().unwrap();
    for name in names {
        assert!(requests[0].headers.contains_key(name), "{name}");
    }
}

#[tokio::test]
async fn a_redirect_with_credentials_in_the_url_is_refused() {
    let broker = Broker::new(
        config(&[]),
        [response(
            302,
            &[("location", b"https://user@other.example/")],
            b"",
        )],
    );
    let result = broker
        .fetch(request("GET", "https://public.example/"))
        .await;
    assert_eq!(result.unwrap_err(), ErrorCode::Policy);
}

#[tokio::test]
async fn an_address_in_the_url_needs_no_name_server() {
    let broker = Broker::new(config(&[]), [response(200, &[], b"done")]);
    let url = "https://[2001:4860:4860::8888]:8443/";
    let (_, body) = broker.fetch(request("GET", url)).await.unwrap();
    assert_eq!(body, b"done");
    assert_eq!(broker.broker.metrics().resolver_calls, 0);
    let audit = broker.audit.lock().unwrap();
    assert_eq!(audit[1]["connected_ip"], "2001:4860:4860::8888");
}
