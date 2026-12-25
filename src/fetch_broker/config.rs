use crate::{
    config::{
        ConfigError, bounded_duration, bounded_nonnegative_number, bounded_number,
        load_signing_key, require_all, required_absolute_path, required_list,
        required_positive_number, required_string,
    },
    fetch_auth::{BrokerAuthCaps, EffectiveLimits},
    fetch_limits,
    fetch_policy::{
        DEFAULT_USER_AGENT, Policies, PolicyConfig, RuntimeUser, default_policies, load_policies,
        sensitive_names,
    },
    fetch_protocol::MAX_METADATA_BYTES,
};
use http::{HeaderName, HeaderValue};
use ipnet::IpNet;
use std::{net::SocketAddr, path::PathBuf, time::Duration};

/// The frame that carries the headers has a fixed size.
const MAX_HEADER_BYTES: u64 = MAX_METADATA_BYTES as u64;
const DEFAULT_NETWORK_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_DNS_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DNS_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const DEFAULT_PRE_AUTH_CONNECTIONS: usize = 64;
const MAX_PRE_AUTH_CONNECTIONS: usize = 1024;
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_TUNNEL_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_SESSIONS: usize = 256;
const MAX_SESSIONS: usize = 4096;
const DEFAULT_REDIRECTS: u8 = 5;
const MAX_REDIRECTS: u8 = 20;
const DEFAULT_AUDIT_FILES: u32 = 5;
const MAX_AUDIT_FILES: u32 = 100;

#[derive(Clone, Debug)]
pub struct BrokerConfig {
    pub socket_path: PathBuf,
    pub peer_uid: u32,
    pub peer_gid: u32,
    pub hmac_key_file: PathBuf,
    /// Accepted as well while the runtimes change to the new key one after the other.
    pub hmac_previous_key_file: Option<PathBuf>,
    pub deny_cidrs: Vec<IpNet>,
    pub dns_servers: Vec<SocketAddr>,
    pub request_header_max_bytes: u64,
    pub request_body_max_bytes: u64,
    pub response_header_max_bytes: u64,
    pub response_network_max_bytes: u64,
    pub response_decoded_max_bytes: u64,
    pub dns_timeout: Duration,
    pub connect_timeout: Duration,
    pub first_byte_timeout: Duration,
    pub total_timeout: Duration,
    pub tunnel_idle_timeout: Duration,
    pub pre_auth_connections: usize,
    pub handshake_timeout: Duration,
    pub max_sessions: usize,
    pub max_concurrency: u16,
    pub max_requests: u16,
    pub max_redirects: u8,
    pub credential_headers: Vec<HeaderName>,
    pub redirect_keep_headers: Vec<HeaderName>,
    pub user_agent: HeaderValue,
    pub audit_path: PathBuf,
    pub audit_max_bytes: u64,
    pub audit_max_files: u32,
    pub policy_version: String,
    pub policies: Policies,
}

impl BrokerConfig {
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        require_enabled(&get)?;
        require_all(
            &get,
            &[
                "AGENT_FETCH_SOCKET",
                "AGENT_FETCH_PEER_UID",
                "AGENT_FETCH_PEER_GID",
                "AGENT_FETCH_HMAC_KEY_FILE",
                "AGENT_FETCH_DNS_SERVERS",
                "AGENT_FETCH_AUDIT_PATH",
                "AGENT_FETCH_POLICY_VERSION",
            ],
        )?;
        let socket_path = required_absolute_path(&get, "AGENT_FETCH_SOCKET")?;
        let peer_uid = required_positive_number(&get, "AGENT_FETCH_PEER_UID")?;
        let peer_gid = required_positive_number(&get, "AGENT_FETCH_PEER_GID")?;
        let hmac_key_file = required_absolute_path(&get, "AGENT_FETCH_HMAC_KEY_FILE")?;
        let hmac_previous_key_file = if is_blank(&get, "AGENT_FETCH_HMAC_PREVIOUS_KEY_FILE") {
            None
        } else {
            let path = required_absolute_path(&get, "AGENT_FETCH_HMAC_PREVIOUS_KEY_FILE")?;
            Some(path)
        };
        let deny_cidrs = if is_blank(&get, "AGENT_FETCH_DENY_CIDRS") {
            Vec::new()
        } else {
            required_list(&get, "AGENT_FETCH_DENY_CIDRS")?
                .into_iter()
                .map(|value| {
                    value.parse().map_err(|_| {
                        ConfigError::new("AGENT_FETCH_DENY_CIDRS must contain valid CIDRs")
                    })
                })
                .collect::<Result<_, _>>()?
        };
        let dns_servers = required_list(&get, "AGENT_FETCH_DNS_SERVERS")?
            .into_iter()
            .map(|value| {
                value.parse().map_err(|_| {
                    ConfigError::new("AGENT_FETCH_DNS_SERVERS must contain socket addresses")
                })
            })
            .collect::<Result<_, _>>()?;
        let credential_headers = header_names(&get, "AGENT_FETCH_CREDENTIAL_HEADERS")?;
        let redirect_keep_headers = header_names(&get, "AGENT_FETCH_REDIRECT_KEEP_HEADERS")?;
        if let Some(name) = sensitive_names(&credential_headers)
            .find(|name| redirect_keep_headers.iter().any(|kept| kept == name))
        {
            return Err(ConfigError::new(format!(
                "AGENT_FETCH_REDIRECT_KEEP_HEADERS must not contain the credential header {name}"
            )));
        }
        // An empty value is an error, because the default policy allows every public site.
        let policies = if get("AGENT_FETCH_POLICY_FILE").is_none() {
            default_policies()
        } else {
            let path = required_absolute_path(&get, "AGENT_FETCH_POLICY_FILE")?;
            let runtime = RuntimeUser {
                uid: peer_uid,
                gid: peer_gid,
            };
            load_policies(&path, runtime)?
        };
        let user_agent = if is_blank(&get, "AGENT_FETCH_USER_AGENT") {
            HeaderValue::from_static(DEFAULT_USER_AGENT)
        } else {
            required_string(&get, "AGENT_FETCH_USER_AGENT")?
                .parse()
                .map_err(|_| {
                    ConfigError::new("AGENT_FETCH_USER_AGENT must be a valid header value")
                })?
        };

        Ok(Self {
            socket_path,
            peer_uid,
            peer_gid,
            hmac_key_file,
            hmac_previous_key_file,
            deny_cidrs,
            dns_servers,
            request_header_max_bytes: bounded_number(
                &get,
                "AGENT_FETCH_REQUEST_HEADER_MAX_BYTES",
                MAX_HEADER_BYTES,
                MAX_HEADER_BYTES,
            )?,
            request_body_max_bytes: bounded_number(
                &get,
                "AGENT_FETCH_REQUEST_BODY_MAX_BYTES",
                fetch_limits::DEFAULT_REQUEST_BYTES,
                fetch_limits::MAX_REQUEST_BYTES,
            )?,
            response_header_max_bytes: bounded_number(
                &get,
                "AGENT_FETCH_RESPONSE_HEADER_MAX_BYTES",
                MAX_HEADER_BYTES,
                MAX_HEADER_BYTES,
            )?,
            response_network_max_bytes: bounded_number(
                &get,
                "AGENT_FETCH_RESPONSE_NETWORK_MAX_BYTES",
                DEFAULT_NETWORK_BYTES,
                fetch_limits::MAX_RESPONSE_BYTES,
            )?,
            response_decoded_max_bytes: bounded_number(
                &get,
                "AGENT_FETCH_RESPONSE_DECODED_MAX_BYTES",
                fetch_limits::DEFAULT_RESPONSE_BYTES,
                fetch_limits::MAX_RESPONSE_BYTES,
            )?,
            dns_timeout: bounded_duration(
                &get,
                "AGENT_FETCH_DNS_TIMEOUT_MS",
                DEFAULT_DNS_TIMEOUT,
                MAX_DNS_TIMEOUT,
            )?,
            connect_timeout: bounded_duration(
                &get,
                "AGENT_FETCH_CONNECT_TIMEOUT_MS",
                DEFAULT_CONNECT_TIMEOUT,
                MAX_CONNECT_TIMEOUT,
            )?,
            first_byte_timeout: bounded_duration(
                &get,
                "AGENT_FETCH_FIRST_BYTE_TIMEOUT_MS",
                DEFAULT_FIRST_BYTE_TIMEOUT,
                MAX_FIRST_BYTE_TIMEOUT,
            )?,
            total_timeout: bounded_duration(
                &get,
                "AGENT_FETCH_TOTAL_TIMEOUT_MS",
                fetch_limits::DEFAULT_TIMEOUT,
                fetch_limits::MAX_TIMEOUT,
            )?,
            tunnel_idle_timeout: bounded_duration(
                &get,
                "AGENT_FETCH_TUNNEL_IDLE_TIMEOUT_MS",
                DEFAULT_TUNNEL_IDLE_TIMEOUT,
                fetch_limits::MAX_TIMEOUT,
            )?,
            pre_auth_connections: bounded_number(
                &get,
                "AGENT_FETCH_PRE_AUTH_CONNECTIONS",
                DEFAULT_PRE_AUTH_CONNECTIONS,
                MAX_PRE_AUTH_CONNECTIONS,
            )?,
            handshake_timeout: bounded_duration(
                &get,
                "AGENT_FETCH_HANDSHAKE_TIMEOUT_MS",
                DEFAULT_HANDSHAKE_TIMEOUT,
                MAX_HANDSHAKE_TIMEOUT,
            )?,
            max_sessions: bounded_number(
                &get,
                "AGENT_FETCH_MAX_SESSIONS",
                DEFAULT_SESSIONS,
                MAX_SESSIONS,
            )?,
            max_concurrency: bounded_number(
                &get,
                "AGENT_FETCH_MAX_CONCURRENCY",
                fetch_limits::DEFAULT_CONCURRENCY,
                fetch_limits::MAX_CONCURRENCY,
            )?,
            max_requests: bounded_number(
                &get,
                "AGENT_FETCH_MAX_REQUESTS",
                fetch_limits::DEFAULT_REQUESTS,
                fetch_limits::MAX_REQUESTS,
            )?,
            max_redirects: bounded_number(
                &get,
                "AGENT_FETCH_MAX_REDIRECTS",
                DEFAULT_REDIRECTS,
                MAX_REDIRECTS,
            )?,
            credential_headers,
            redirect_keep_headers,
            user_agent,
            audit_path: required_absolute_path(&get, "AGENT_FETCH_AUDIT_PATH")?,
            audit_max_bytes: bounded_nonnegative_number(
                &get,
                "AGENT_FETCH_AUDIT_MAX_BYTES",
                0,
                u64::MAX / 2,
            )?,
            audit_max_files: bounded_number(
                &get,
                "AGENT_FETCH_AUDIT_MAX_FILES",
                DEFAULT_AUDIT_FILES,
                MAX_AUDIT_FILES,
            )?,
            policy_version: required_string(&get, "AGENT_FETCH_POLICY_VERSION")?,
            policies,
        })
    }

    pub fn policy_config(&self) -> PolicyConfig {
        PolicyConfig {
            deny_cidrs: self.deny_cidrs.clone(),
            credential_header_names: self.credential_headers.clone(),
            redirect_keep_headers: self.redirect_keep_headers.clone(),
            user_agent: self.user_agent.clone(),
            request_header_bytes: self.request_header_max_bytes,
            response_header_bytes: self.response_header_max_bytes,
            response_network_bytes: self.response_network_max_bytes,
            response_decoded_bytes: self.response_decoded_max_bytes,
            max_redirects: self.max_redirects,
        }
    }

    pub fn auth_caps(&self) -> BrokerAuthCaps {
        BrokerAuthCaps {
            policy_version: self.policy_version.clone(),
            limits: EffectiveLimits {
                max_concurrency: self.max_concurrency,
                max_requests: self.max_requests,
                max_request_bytes: self.request_body_max_bytes,
                max_response_bytes: self.response_decoded_max_bytes,
            },
            max_future_iat: Duration::from_secs(5),
        }
    }

    /// The current key is the first one.
    pub fn load_signing_keys(&self) -> Result<Vec<Vec<u8>>, ConfigError> {
        let mut keys = vec![load_signing_key(
            "AGENT_FETCH_HMAC_KEY_FILE",
            &self.hmac_key_file,
        )?];
        if let Some(path) = &self.hmac_previous_key_file {
            keys.push(load_signing_key(
                "AGENT_FETCH_HMAC_PREVIOUS_KEY_FILE",
                path,
            )?);
        }
        Ok(keys)
    }
}

fn require_enabled(get: &impl Fn(&str) -> Option<String>) -> Result<(), ConfigError> {
    match get("AGENT_FETCH_ENABLED").as_deref() {
        None | Some("true") => Ok(()),
        Some("false") => Err(ConfigError::new(
            "AGENT_FETCH_ENABLED is false, the broker does not start",
        )),
        Some(_) => Err(ConfigError::new(
            "AGENT_FETCH_ENABLED must be exactly true or false",
        )),
    }
}

fn header_names(
    get: &impl Fn(&str) -> Option<String>,
    variable: &str,
) -> Result<Vec<HeaderName>, ConfigError> {
    if is_blank(get, variable) {
        return Ok(Vec::new());
    }
    required_list(get, variable)?
        .into_iter()
        .map(|name| {
            name.parse()
                .map_err(|_| ConfigError::new(format!("{variable} must contain header names")))
        })
        .collect()
}

fn is_blank(get: &impl Fn(&str) -> Option<String>, name: &str) -> bool {
    get(name).is_none_or(|value| value.trim().is_empty())
}
