//! Limits that the runtime, the broker and the fetch command share. The default applies if nothing
//! is configured, the maximum is what an operator can configure.

use std::time::Duration;

/// Time for one request, including redirects and both bodies.
pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const MAX_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Requests of one command that may run at the same time.
pub(crate) const DEFAULT_CONCURRENCY: u16 = 2;
pub(crate) const MAX_CONCURRENCY: u16 = 16;

/// All requests of one command.
pub(crate) const DEFAULT_REQUESTS: u16 = 20;
pub(crate) const MAX_REQUESTS: u16 = 1000;

pub(crate) const DEFAULT_REQUEST_BYTES: u64 = 8 * 1024 * 1024;
pub(crate) const MAX_REQUEST_BYTES: u64 = 256 * 1024 * 1024;

/// Size of a decoded response body.
pub(crate) const DEFAULT_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const MAX_RESPONSE_BYTES: u64 = 1024 * 1024 * 1024;

/// Tells the fetch command in the sandbox how large a request body may be.
pub(crate) const REQUEST_BYTES_VARIABLE: &str = "AGENT_FETCH_REQUEST_BODY_MAX_BYTES";
