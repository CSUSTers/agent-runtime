//! The named policies of the broker.

use super::{
    PUBLIC_POLICY, PolicyCode, PolicyError, ReviewedTarget, TargetHost, header::is_forbidden,
    policy_error, valid_policy_name,
};
use crate::{config::ConfigError, fetch_broker::tls_config, fetch_protocol::FetchCredentials};
use http::{HeaderName, HeaderValue, Method};
use ipnet::IpNet;
use rustls::{
    ClientConfig,
    pki_types::{CertificateDer, pem::PemObject as _},
};
use serde::{
    Deserialize, Deserializer,
    de::{Error as _, MapAccess, Visitor},
};
use std::{
    collections::BTreeMap,
    fmt,
    fs::File,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

pub type Policies = BTreeMap<String, Arc<PolicyRules>>;

/// What the commands with one policy may do in addition to the checks that apply to everybody.
#[derive(Clone, Debug, Default)]
pub struct PolicyRules {
    /// `None` allows every host.
    allow_hosts: Option<Vec<HostPattern>>,
    credentials: Vec<Credential>,
    private_targets: Vec<PrivateTarget>,
    allow_connect: bool,
}

/// A service in a private network that the commands may use.
#[derive(Clone, Debug)]
pub(crate) struct PrivateTarget {
    host: TargetHost,
    port: u16,
    /// Its addresses may be in these networks, although they are private.
    pub(crate) networks: Vec<IpNet>,
    /// Trusts an additional certificate authority, for this service alone.
    pub(crate) tls: Option<Arc<ClientConfig>>,
}

/// A policy can only open networks within these, so never loopback or link-local addresses.
const PRIVATE_NETWORKS: [&str; 5] = [
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "fc00::/7",
];

/// A header that the broker adds, so that the command does not need to know its value.
#[derive(Clone, Debug)]
struct Credential {
    host: TargetHost,
    port: u16,
    header: HeaderName,
    value: CredentialValue,
}

#[derive(Clone, Debug)]
enum CredentialValue {
    Known(HeaderValue),
    /// The request for the command has to contain it under this name.
    FromRequest(String),
}

#[derive(Clone, Debug)]
struct HostPattern {
    /// Matches the subdomains of `host` and not `host` itself.
    subdomains: bool,
    host: TargetHost,
    /// `None` matches 80 and 443.
    port: Option<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    #[serde(deserialize_with = "unique_names")]
    policies: BTreeMap<String, RawPolicy>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPolicy {
    #[serde(default, deserialize_with = "list")]
    allow_hosts: Option<Vec<String>>,
    #[serde(default)]
    credentials: Vec<RawCredential>,
    #[serde(default)]
    private_targets: Vec<RawPrivateTarget>,
    #[serde(default)]
    allow_connect: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPrivateTarget {
    host: String,
    port: u16,
    cidrs: Vec<String>,
    ca_file: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCredential {
    host: String,
    header: String,
    value_file: Option<PathBuf>,
    from_request: Option<String>,
}

/// The user of the runtime. Commands have the same one.
#[derive(Clone, Copy)]
pub(crate) struct RuntimeUser {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
}

/// Without a policy file there is only `public`, which allows every public address.
pub(crate) fn default_policies() -> Policies {
    Policies::from([(PUBLIC_POLICY.to_string(), Arc::default())])
}

pub(crate) fn load_policies(path: &Path, runtime: RuntimeUser) -> Result<Policies, ConfigError> {
    let invalid = |reason: String| {
        ConfigError::new(format!(
            "the fetch policy file {} is invalid: {reason}",
            path.display()
        ))
    };
    let contents = std::fs::read(path).map_err(|error| invalid(error.to_string()))?;
    let file: PolicyFile =
        serde_json::from_slice(&contents).map_err(|error| invalid(error.to_string()))?;
    file.policies
        .into_iter()
        .map(|(name, policy)| {
            if name == super::NO_FETCH_POLICY {
                return Err(invalid(format!("the policy name {name} is reserved")));
            }
            if !valid_policy_name(&name) {
                return Err(invalid(format!("the policy name {name:?} is not allowed")));
            }
            let rules = PolicyRules::from_file(policy, runtime)
                .map_err(|reason| invalid(format!("policy {name}: {reason}")))?;
            Ok((name, Arc::new(rules)))
        })
        .collect()
}

impl PolicyRules {
    fn from_file(policy: RawPolicy, runtime: RuntimeUser) -> Result<Self, String> {
        let allow_hosts = policy
            .allow_hosts
            .map(|hosts| hosts.iter().map(|host| HostPattern::parse(host)).collect())
            .transpose()?;
        if policy.allow_connect && allow_hosts.is_none() {
            return Err("allow_connect needs allow_hosts".to_string());
        }
        let mut rules = Self {
            allow_hosts,
            allow_connect: policy.allow_connect,
            credentials: Vec::new(),
            private_targets: Vec::new(),
        };
        for target in policy.private_targets {
            let host = target.host.clone();
            let target = PrivateTarget::from_file(target)
                .map_err(|reason| format!("private target {host:?}: {reason}"))?;
            rules.private_targets.push(target);
        }
        for credential in policy.credentials {
            let host = credential.host.clone();
            let credential = rules
                .read_credential(credential, runtime)
                .map_err(|reason| format!("credential for {host:?}: {reason}"))?;
            rules.credentials.push(credential);
        }
        Ok(rules)
    }

    fn read_credential(
        &self,
        raw: RawCredential,
        runtime: RuntimeUser,
    ) -> Result<Credential, String> {
        // Without the list a command could send everything that it gets with the credential to any
        // site.
        if self.allow_hosts.is_none() {
            return Err("the policy needs allow_hosts".to_string());
        }
        let (host, port) =
            parse_host(&raw.host).ok_or("not a host like example.com or example.com:8443")?;
        let port = port.unwrap_or(443);
        if !self.allows(&host, port) {
            return Err("allow_hosts does not contain the host".to_string());
        }
        let header = raw
            .header
            .parse::<HeaderName>()
            .ok()
            .filter(|name| !is_forbidden(name))
            .ok_or_else(|| format!("the header {:?} is not allowed", raw.header))?;
        let value = match (raw.value_file, raw.from_request) {
            (Some(path), None) => read_secret_header(&path, runtime)
                .map(CredentialValue::Known)
                .map_err(|reason| format!("{}: {reason}", path.display()))?,
            (None, Some(name)) if valid_policy_name(&name) => CredentialValue::FromRequest(name),
            (None, Some(_)) => {
                return Err(
                    "from_request must consist of at most 64 letters, digits, '-', '_' or '.'"
                        .to_string(),
                );
            }
            _ => return Err("exactly one of value_file and from_request is needed".to_string()),
        };
        Ok(Credential {
            host,
            port,
            header,
            value,
        })
    }

    /// The broker cannot see what goes through a tunnel, so it is only for TLS.
    pub(crate) fn check_tunnel(&self, target: &ReviewedTarget) -> Result<(), PolicyError> {
        if !self.allow_connect {
            return Err(policy_error(
                PolicyCode::TunnelNotAllowed,
                "the fetch policy of this command does not allow tunnels with CONNECT",
            ));
        }
        if target.port != 443 {
            return Err(policy_error(
                PolicyCode::TunnelNotAllowed,
                "a tunnel is only possible to port 443",
            ));
        }
        self.check_host(target)
    }

    fn allows(&self, host: &TargetHost, port: u16) -> bool {
        self.private_target(host, port).is_some()
            || self
                .allow_hosts
                .as_ref()
                .is_none_or(|hosts| hosts.iter().any(|pattern| pattern.matches(host, port)))
    }

    pub(crate) fn private_target(&self, host: &TargetHost, port: u16) -> Option<&PrivateTarget> {
        let host = without_final_dot(host);
        self.private_targets
            .iter()
            .find(|target| target.host == host && target.port == port)
    }

    /// The rules for a command whose request contains these values.
    pub(crate) fn with_credentials(&self, sent: &FetchCredentials) -> Self {
        let mut rules = self.clone();
        for credential in &mut rules.credentials {
            if let CredentialValue::FromRequest(name) = &credential.value
                && let Some(value) = sent.get(name)
                && let Some(value) = secret_header(value.expose_secret().as_bytes())
            {
                credential.value = CredentialValue::Known(value);
            }
        }
        rules
    }

    /// The headers to add to this one request, or the name of one whose value is missing. A request
    /// after a redirect is judged anew. A plain HTTP server could be anybody, and an answer to
    /// TRACE contains the headers of the request.
    pub(crate) fn credentials_for(
        &self,
        method: &Method,
        target: &ReviewedTarget,
    ) -> Result<Vec<(&HeaderName, &HeaderValue)>, &str> {
        let host = without_final_dot(&target.host);
        let safe = target.url.scheme() == "https"
            && !["TRACE", "TRACK"]
                .iter()
                .any(|echo| method.as_str().eq_ignore_ascii_case(echo));
        self.credentials
            .iter()
            .filter(|entry| safe && entry.host == host && entry.port == target.port)
            .map(|entry| match &entry.value {
                CredentialValue::Known(value) => Ok((&entry.header, value)),
                CredentialValue::FromRequest(name) => Err(name.as_str()),
            })
            .collect()
    }

    /// The site could answer with a session that is as good as the credential.
    pub(crate) fn hides_cookies(&self) -> bool {
        !self.credentials.is_empty()
    }

    /// Comes before the resolution of the name. The addresses are still checked afterwards.
    pub(crate) fn check_host(&self, target: &ReviewedTarget) -> Result<(), PolicyError> {
        if self.allows(&target.host, target.port) {
            return Ok(());
        }
        Err(policy_error(
            PolicyCode::HostNotAllowed,
            "the fetch policy of this command does not allow the host",
        ))
    }
}

impl PrivateTarget {
    fn from_file(raw: RawPrivateTarget) -> Result<Self, String> {
        let Some((host, None)) = parse_host(&raw.host) else {
            return Err("not a host like example.com".to_string());
        };
        if raw.port == 0 {
            return Err("port must not be 0".to_string());
        }
        if raw.cidrs.is_empty() {
            return Err("cidrs must not be empty".to_string());
        }
        let networks = raw
            .cidrs
            .iter()
            .map(|cidr| {
                cidr.parse::<IpNet>()
                    .ok()
                    .filter(|network| {
                        PRIVATE_NETWORKS
                            .iter()
                            .any(|private| private.parse::<IpNet>().unwrap().contains(network))
                    })
                    .ok_or_else(|| {
                        format!("{cidr:?} is not within {}", PRIVATE_NETWORKS.join(", "))
                    })
            })
            .collect::<Result<_, _>>()?;
        let tls = raw
            .ca_file
            .map(|path| {
                trust_additionally(&path).map_err(|reason| format!("{}: {reason}", path.display()))
            })
            .transpose()?;
        Ok(Self {
            host,
            port: raw.port,
            networks,
            tls,
        })
    }
}

impl HostPattern {
    fn parse(raw: &str) -> Result<Self, String> {
        let (subdomains, rest) = match raw.strip_prefix("*.") {
            Some(rest) => (true, rest),
            None => (false, raw),
        };
        let (host, port) = parse_host(rest).ok_or_else(|| {
            format!("{raw:?} is not a host like example.com, *.example.com or example.com:8443")
        })?;
        if subdomains && matches!(host, TargetHost::Address(_)) {
            return Err(format!("{raw:?} is an address and has no subdomains"));
        }
        Ok(Self {
            subdomains,
            host,
            port,
        })
    }

    fn matches(&self, host: &TargetHost, port: u16) -> bool {
        let port = match self.port {
            Some(allowed) => port == allowed,
            None => matches!(port, 80 | 443),
        };
        port && match (&self.host, &without_final_dot(host)) {
            (TargetHost::Name(host), TargetHost::Name(name)) if self.subdomains => name
                .strip_suffix(host.as_str())
                .is_some_and(|prefix| prefix.len() > 1 && prefix.ends_with('.')),
            (host, target) => host == target,
        }
    }
}

/// The parser is the one that also reads the URLs, so that both sides are spelled the same.
fn parse_host(raw: &str) -> Option<(TargetHost, Option<u16>)> {
    if raw.contains('*') {
        return None;
    }
    let (host, port) = if raw.parse::<IpAddr>().is_ok() || raw.ends_with(']') {
        (raw, None)
    } else {
        match raw.rsplit_once(':') {
            Some((host, port)) => (host, Some(port.parse().ok().filter(|port| *port > 0)?)),
            None => (raw, None),
        }
    };
    let host = match host.parse() {
        Ok(address) => TargetHost::Address(address),
        Err(_) => match url::Host::parse(host).ok()? {
            url::Host::Domain(name) => TargetHost::Name(name),
            url::Host::Ipv4(address) => TargetHost::Address(address.into()),
            url::Host::Ipv6(address) => TargetHost::Address(address.into()),
        },
    };
    Some((without_final_dot(&host), port))
}

/// `example.com.` is the same host as `example.com`.
fn without_final_dot(host: &TargetHost) -> TargetHost {
    match host {
        TargetHost::Name(name) => {
            TargetHost::Name(name.strip_suffix('.').unwrap_or(name).to_string())
        }
        address => address.clone(),
    }
}

fn trust_additionally(ca_file: &Path) -> Result<Arc<ClientConfig>, String> {
    let certificates = CertificateDer::pem_file_iter(ca_file)
        .and_then(|certificates| certificates.collect::<Result<Vec<_>, _>>())
        .map_err(|error| error.to_string())?;
    if certificates.is_empty() {
        return Err("the file contains no certificate".to_string());
    }
    tls_config(certificates).map_err(|error| error.to_string())
}

fn read_secret_header(path: &Path, runtime: RuntimeUser) -> Result<HeaderValue, String> {
    use std::io::Read as _;

    let mut file = File::open(path).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        let readable = metadata.mode() & 0o004 != 0
            || metadata.uid() == runtime.uid
            || (metadata.gid() == runtime.gid && metadata.mode() & 0o040 != 0);
        if readable {
            return Err(
                "the user of the runtime can read this file, only the user of the broker \
                 may read it (mode 0400)"
                    .to_string(),
            );
        }
    }
    #[cfg(not(unix))]
    let _ = (runtime.uid, runtime.gid);
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)
        .map_err(|error| error.to_string())?;
    let value = contents.strip_suffix(b"\n").unwrap_or(&contents);
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    secret_header(value).ok_or_else(|| "the content is not a header value".to_string())
}

/// Marked as sensitive, so it does not appear in debug output.
pub(crate) fn secret_header(value: &[u8]) -> Option<HeaderValue> {
    let mut value = HeaderValue::from_bytes(value)
        .ok()
        .filter(|value| !value.is_empty())?;
    value.set_sensitive(true);
    Some(value)
}

/// Only a missing list allows every host. A `null` could stand for a list that somebody forgot.
fn list<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<String>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

/// serde keeps the last of several entries with the same name, which could be the laxer one.
fn unique_names<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, RawPolicy>, D::Error> {
    struct Names;

    impl<'de> Visitor<'de> for Names {
        type Value = BTreeMap<String, RawPolicy>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("policies by name")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut policies = BTreeMap::new();
            while let Some((name, policy)) = map.next_entry::<String, RawPolicy>()? {
                if policies.contains_key(&name) {
                    return Err(A::Error::custom(format!("policy {name} is defined twice")));
                }
                policies.insert(name, policy);
            }
            Ok(policies)
        }
    }

    deserializer.deserialize_map(Names)
}
