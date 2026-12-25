mod budget;
mod header;
mod ip;
mod redirect;
mod rules;
mod target;

pub use budget::BudgetTracker;
pub(crate) use header::sensitive_names;
pub use header::{DEFAULT_USER_AGENT, HeaderPolicy};
pub(crate) use redirect::is_followed;
pub use redirect::{RedirectDecision, RedirectPolicy};
pub use rules::{Policies, PolicyRules};
pub(crate) use rules::{RuntimeUser, default_policies, load_policies, secret_header};
pub use target::{ApprovedTarget, ReviewedTarget, TargetHost, TargetPolicy};

use http::{HeaderName, HeaderValue};
use ipnet::IpNet;
use std::{error::Error, fmt};

/// Applies when neither the request, its token nor the configuration names a policy.
pub const PUBLIC_POLICY: &str = "public";
/// No access to the network at all. The runtime enforces it, the broker never sees it.
pub const NO_FETCH_POLICY: &str = "none";

pub fn valid_policy_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyConfig {
    pub deny_cidrs: Vec<IpNet>,
    /// In addition to the built-in names. The audit marks them.
    pub credential_header_names: Vec<HeaderName>,
    /// In addition to the built-in names, these follow a redirect to another origin.
    pub redirect_keep_headers: Vec<HeaderName>,
    pub user_agent: HeaderValue,
    pub request_header_bytes: u64,
    pub response_header_bytes: u64,
    pub response_network_bytes: u64,
    pub response_decoded_bytes: u64,
    pub max_redirects: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyCode {
    InvalidUrl,
    UnsupportedScheme,
    AmbiguousAuthority,
    InvalidHost,
    InvalidPort,
    EmptyAnswers,
    RestrictedAddress,
    HostNotAllowed,
    TunnelNotAllowed,
    InvalidHeader,
    ForbiddenHeader,
    BudgetExceeded,
    TooManyRedirects,
    HttpsDowngrade,
    BodyNotReplayable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyError {
    code: PolicyCode,
    message: &'static str,
}

impl PolicyError {
    pub fn code(&self) -> PolicyCode {
        self.code
    }

    pub fn message(&self) -> &'static str {
        self.message
    }
}

impl fmt::Display for PolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl Error for PolicyError {}

pub(crate) fn policy_error(code: PolicyCode, message: &'static str) -> PolicyError {
    PolicyError { code, message }
}
