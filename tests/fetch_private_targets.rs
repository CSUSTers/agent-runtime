//! Services in private networks that a policy opens, and certificate authorities for them.

#[path = "support/broker.rs"]
mod broker;
#[path = "support/tls.rs"]
mod tls;

use agent_runtime::{
    fetch_broker::{BrokerConfig, ConfigError},
    fetch_protocol::ErrorCode,
};
use broker::{Broker, request, response};
use std::net::SocketAddr;
use tls::Authority;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
};

fn load(policy: &str, deny: &str, ca: &str) -> Result<BrokerConfig, ConfigError> {
    let directory = tempfile::tempdir().unwrap();
    let ca_file = directory.path().join("ca.pem");
    std::fs::write(&ca_file, ca).unwrap();
    // JSON, so a path with backslashes needs quoting.
    let ca_file = serde_json::to_string(&ca_file).unwrap();
    let policies = format!(r#"{{"policies": {{"intranet": {policy}}}}}"#);
    let path = directory.path().join("policies.json");
    std::fs::write(&path, policies.replace("CA_FILE", &ca_file)).unwrap();
    broker::try_config(&[
        ("AGENT_FETCH_POLICY_FILE", path.to_str().unwrap()),
        ("AGENT_FETCH_DENY_CIDRS", deny),
    ])
}

fn target(host: &str, cidrs: &str) -> String {
    format!(r#"{{"private_targets": [{{"host": "{host}", "port": 443, "cidrs": [{cidrs}]}}]}}"#)
}

async fn fetch(policy: &str, deny: &str, url: &str) -> Result<(), ErrorCode> {
    let config = load(policy, deny, "").unwrap();
    let broker = Broker::new(config, [response(200, &[], b"")]).with_policy("intranet");
    broker.fetch(request("GET", url)).await.map(|_| ())
}

const DENY: &str = "192.0.2.0/24";
const TEN: &str = r#""10.20.0.0/16""#;

#[tokio::test]
async fn host_port_and_every_address_must_match() {
    // The test resolver reads the addresses from the name.
    let host = "10-20-0-1.private.example";
    let both = "10-20-0-1.10-20-0-2.private.example";
    let public_too = "10-20-0-1.8-8-8-8.private.example";
    let other_too = "10-20-0-1.10-21-0-1.private.example";
    let outside = "10-21-0-1.private.example";
    for (listed, url, allowed) in [
        (host, format!("https://{host}/"), true),
        (host, format!("https://{host}./"), true),
        (both, format!("https://{both}/"), true),
        (public_too, format!("https://{public_too}/"), true),
        (other_too, format!("https://{other_too}/"), false),
        (outside, format!("https://{outside}/"), false),
        (host, format!("https://{both}/"), false),
        (host, format!("https://{host}:8443/"), false),
        (host, format!("http://{host}/"), false),
        (host, "https://10.20.0.1/".to_string(), false),
        // Without allow_hosts, public sites stay available.
        (host, "https://public.example/".to_string(), true),
    ] {
        let result = fetch(&target(listed, TEN), DENY, &url).await;
        let expected = if allowed {
            Ok(())
        } else {
            Err(ErrorCode::Policy)
        };
        assert_eq!(result, expected, "{listed}: {url}");
    }
}

#[tokio::test]
async fn denied_networks_and_metadata_services_stay_closed() {
    let host = "10-20-0-1.private.example";
    let url = format!("https://{host}/");
    let result = fetch(&target(host, TEN), "10.20.0.0/24", &url).await;
    assert_eq!(result, Err(ErrorCode::Policy));

    for (address, network, allowed) in [
        ("100.100.100.200", "100.64.0.0/10", false),
        ("100.100.100.201", "100.64.0.0/10", true),
        ("fd00:ec2::254", "fc00::/7", false),
        ("fd00:ec2::23", "fc00::/7", false),
        ("fd20:ce::254", "fc00::/7", false),
        ("fd00:c1::a9fe:a9fe", "fc00::/7", false),
        ("fd00:ec2::255", "fc00::/7", true),
    ] {
        let url = match address.contains(':') {
            true => format!("https://[{address}]/"),
            false => format!("https://{address}/"),
        };
        let policy = target(address, &format!("{network:?}"));
        assert_eq!(
            fetch(&policy, DENY, &url).await.is_ok(),
            allowed,
            "{address}"
        );
    }
}

#[tokio::test]
async fn private_targets_are_allowed_hosts_and_reachable_by_redirect() {
    let private = "10-20-0-1.private.example";
    let policy = target(private, TEN).replacen('{', r#"{"allow_hosts": ["start.example"], "#, 1);
    let config = load(&policy, DENY, "").unwrap();
    for (location, allowed) in [
        (format!("https://{private}/"), true),
        ("https://10-21-0-1.private.example/".to_string(), false),
        ("https://public.example/".to_string(), false),
    ] {
        let redirect = response(302, &[("location", location.as_bytes())], b"");
        let broker = Broker::new(config.clone(), [redirect, response(200, &[], b"")]);
        let broker = broker.with_policy("intranet");
        let head = request("GET", "https://start.example/");
        assert_eq!(broker.fetch(head).await.is_ok(), allowed, "{location}");
    }
}

#[test]
fn only_private_networks_can_be_opened() {
    let load = |cidrs: &str| load(&target("git.example", cidrs), DENY, "").map(|_| ());
    for network in ["10.0.0.0/8", "172.16.0.0/12", "192.168.1.0/24", "fd12::/16"] {
        load(&format!("{network:?}")).unwrap();
    }
    for network in [
        "127.0.0.0/8",
        "169.254.0.0/16",
        "0.0.0.0/0",
        "10.0.0.0/7",
        "8.8.8.0/24",
        "::1/128",
        "::/0",
        "fe80::/10",
        "::ffff:10.0.0.0/104",
        "10.0.0.1",
    ] {
        let error = load(&format!("{TEN}, {network:?}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains(&format!("{network:?}")), "{error}");
        assert!(error.contains("git.example"), "{error}");
    }
    assert!(load("").unwrap_err().to_string().contains("empty"));
}

/// Answers every request with the same page.
async fn start_server(authority: &Authority, names: &[&str]) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let acceptor = authority.acceptor(names);
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            // Fails if the client does not trust the certificate.
            if let Ok(mut stream) = acceptor.accept(stream).await {
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await;
                let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\n\r\nprivate";
                let _ = stream.write_all(answer).await;
            }
        }
    });
    address
}

#[tokio::test]
async fn an_additional_authority_counts_for_its_target_only() {
    let private = "10-20-0-1.private.example";
    let without_ca = "10-20-0-2.private.example";
    let public = "public.example";
    let policy = format!(
        r#"{{"private_targets": [
            {{"host": "{private}", "port": 443, "cidrs": [{TEN}], "ca_file": CA_FILE}},
            {{"host": "{without_ca}", "port": 443, "cidrs": [{TEN}]}}
        ]}}"#
    );
    let authority = Authority::new();
    let server = start_server(&authority, &[private, without_ca, public]).await;
    let config = load(&policy, DENY, &authority.pem).unwrap();
    let broker = Broker::new(config, [])
        .with_policy("intranet")
        .with_local_server(server);
    let fetch = |host| broker.fetch(request("GET", host));

    let (_, body) = fetch("https://10-20-0-1.private.example/").await.unwrap();
    assert_eq!(body, b"private");
    for url in [
        "https://10-20-0-2.private.example/",
        "https://public.example/",
    ] {
        assert_eq!(fetch(url).await.unwrap_err(), ErrorCode::Network, "{url}");
    }

    // The certificate still has to be for this host.
    let other = start_server(&authority, &["other.example"]).await;
    let broker = broker.with_local_server(other);
    let result = broker.fetch(request("GET", "https://10-20-0-1.private.example/"));
    assert_eq!(result.await.unwrap_err(), ErrorCode::Network);
}

#[test]
fn a_useless_authority_file_stops_the_broker() {
    let policy = target("git.example", TEN).replace("]}]", r#"], "ca_file": CA_FILE}]"#);
    let broken = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    for ca in ["", "no certificate", broken] {
        let error = load(&policy, DENY, ca).unwrap_err().to_string();
        assert!(
            error.contains("ca.pem") && error.contains("git.example"),
            "{error}"
        );
    }
    load(&policy, DENY, &Authority::new().pem).unwrap();
}
