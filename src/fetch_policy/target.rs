use super::{PolicyCode, PolicyConfig, PolicyError, ip::is_restricted, policy_error};
use ipnet::IpNet;
use rustls::ClientConfig;
use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex, PoisonError},
};
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TargetHost {
    Name(String),
    Address(IpAddr),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewedTarget {
    pub url: Url,
    pub host: TargetHost,
    pub port: u16,
}

#[derive(Debug)]
pub struct ApprovedTarget {
    pub reviewed: ReviewedTarget,
    pub addresses: Vec<SocketAddr>,
    /// The connector sets this as soon as an address has accepted the connection.
    pub connected: Arc<Mutex<Option<IpAddr>>>,
    /// Replaces the usual configuration of the connector.
    pub tls: Option<Arc<ClientConfig>>,
}

impl ApprovedTarget {
    pub fn record_connection(&self, address: IpAddr) {
        *self
            .connected
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(address);
    }
}

#[derive(Clone, Debug)]
pub struct TargetPolicy {
    config: PolicyConfig,
}

impl TargetPolicy {
    pub fn new(config: PolicyConfig) -> Self {
        Self { config }
    }

    pub fn normalize(&self, raw: &str) -> Result<ReviewedTarget, PolicyError> {
        let url = Url::parse(raw)
            .map_err(|_| policy_error(PolicyCode::InvalidUrl, "URL cannot be parsed"))?;
        review_url(url)
    }

    /// Addresses in `open_networks` are allowed although they are private.
    pub fn review_answers(
        &self,
        target: ReviewedTarget,
        answers: &[IpAddr],
        open_networks: &[IpNet],
    ) -> Result<ApprovedTarget, PolicyError> {
        if answers.is_empty() {
            return Err(policy_error(
                PolicyCode::EmptyAnswers,
                "target resolution returned no addresses",
            ));
        }
        if answers
            .iter()
            .any(|answer| is_restricted(*answer, &self.config.deny_cidrs, open_networks))
        {
            return Err(policy_error(
                PolicyCode::RestrictedAddress,
                "target resolves to a restricted address",
            ));
        }
        let mut addresses = Vec::with_capacity(answers.len());
        for answer in answers {
            let address = SocketAddr::new(*answer, target.port);
            if !addresses.contains(&address) {
                addresses.push(address);
            }
        }
        Ok(ApprovedTarget {
            reviewed: target,
            addresses,
            connected: Arc::default(),
            tls: None,
        })
    }
}

pub(super) fn resolve_redirect(
    current: &ReviewedTarget,
    location: &str,
) -> Result<ReviewedTarget, PolicyError> {
    let url = current.url.join(location).map_err(|_| {
        policy_error(
            PolicyCode::InvalidUrl,
            "redirect location cannot be resolved",
        )
    })?;
    review_url(url)
}

/// DNS, the address check, the connection and the request all use the result of one parser, so
/// every spelling of a host that the parser accepts means the same to each of them.
fn review_url(mut url: Url) -> Result<ReviewedTarget, PolicyError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(policy_error(
            PolicyCode::UnsupportedScheme,
            "only HTTP and HTTPS URLs are allowed",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(policy_error(
            PolicyCode::AmbiguousAuthority,
            "URL user information is not allowed",
        ));
    }
    url.set_fragment(None);
    let host = match url.host() {
        Some(url::Host::Domain(name)) => TargetHost::Name(name.to_string()),
        Some(url::Host::Ipv4(address)) => TargetHost::Address(IpAddr::V4(address)),
        Some(url::Host::Ipv6(address)) => TargetHost::Address(IpAddr::V6(address)),
        None => {
            return Err(policy_error(
                PolicyCode::InvalidHost,
                "URL host is required",
            ));
        }
    };
    let port = url
        .port_or_known_default()
        .ok_or_else(|| policy_error(PolicyCode::InvalidPort, "URL port is not available"))?;
    Ok(ReviewedTarget { url, host, port })
}
