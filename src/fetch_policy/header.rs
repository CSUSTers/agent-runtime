use super::{PolicyCode, PolicyConfig, PolicyError, budget::header_wire_bytes, policy_error};
use http::{HeaderMap, HeaderName, HeaderValue};

pub const DEFAULT_USER_AGENT: &str = concat!(
    "agent-runtime/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/CSUSTers/agent-runtime)"
);

/// There is no complete list of the headers that carry credentials, so only these follow a
/// redirect to another origin.
const SAFE_FOR_OTHER_ORIGINS: [&str; 4] = ["accept", "accept-language", "range", "user-agent"];

pub(super) fn keep_for_other_origin(headers: HeaderMap, configured: &[HeaderName]) -> HeaderMap {
    let mut kept = HeaderMap::new();
    let mut current = None;
    for (name, value) in headers {
        // The name comes only with the first of several values.
        current = name.or(current);
        let name = current.as_ref().expect("the first value has a name");
        if SAFE_FOR_OTHER_ORIGINS.contains(&name.as_str()) || configured.contains(name) {
            kept.append(name.clone(), value);
        }
    }
    kept
}

#[derive(Clone, Debug)]
pub struct HeaderPolicy {
    config: PolicyConfig,
}

impl HeaderPolicy {
    pub fn new(config: PolicyConfig) -> Self {
        Self { config }
    }

    /// Whether the value of the header is probably a credential.
    pub fn is_sensitive(&self, name: &str) -> bool {
        sensitive_names(&self.config.credential_header_names)
            .any(|known| name.eq_ignore_ascii_case(known))
    }

    pub fn review(&self, raw: &[(String, String)]) -> Result<HeaderMap, PolicyError> {
        let mut headers = HeaderMap::new();
        for (raw_name, raw_value) in raw {
            let name = parse_name(raw_name)?;
            if is_forbidden(&name) {
                return Err(policy_error(
                    PolicyCode::ForbiddenHeader,
                    "transport headers are not allowed",
                ));
            }
            let value = parse_value(raw_value)?;
            if name.as_str() == "user-agent" {
                headers.insert(name, value);
            } else {
                headers.append(name, value);
            }
        }
        if !headers.contains_key("user-agent") {
            headers.insert(
                HeaderName::from_static("user-agent"),
                self.config.user_agent.clone(),
            );
        }
        let wire_bytes = headers
            .iter()
            .map(|(name, value)| header_wire_bytes(name.as_str().as_bytes(), value.as_bytes()))
            .sum::<u64>();
        if wire_bytes > self.config.request_header_bytes {
            return Err(policy_error(
                PolicyCode::BudgetExceeded,
                "request headers exceed the byte limit",
            ));
        }
        Ok(headers)
    }
}

fn parse_name(raw: &str) -> Result<HeaderName, PolicyError> {
    HeaderName::from_bytes(raw.as_bytes())
        .map_err(|_| policy_error(PolicyCode::InvalidHeader, "header name is not an RFC token"))
}

fn parse_value(raw: &str) -> Result<HeaderValue, PolicyError> {
    HeaderValue::from_bytes(raw.as_bytes()).map_err(|_| {
        policy_error(
            PolicyCode::InvalidHeader,
            "header value is not valid HTTP field content",
        )
    })
}

pub(crate) fn sensitive_names(configured: &[HeaderName]) -> impl Iterator<Item = &str> {
    [
        "authorization",
        "cookie",
        "x-api-key",
        "api-key",
        "private-token",
        "x-auth-token",
        "x-goog-api-key",
    ]
    .into_iter()
    .chain(configured.iter().map(HeaderName::as_str))
}

pub(super) fn is_forbidden(name: &HeaderName) -> bool {
    let name = name.as_str();
    matches!(
        name,
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "upgrade"
            | "te"
            | "trailer"
            | "proxy-authorization"
            | "proxy-authenticate"
            | "proxy-connection"
            | "keep-alive"
    )
}
