use super::{
    PolicyCode, PolicyConfig, PolicyError, ReviewedTarget, header::keep_for_other_origin,
    policy_error, target::resolve_redirect,
};
use http::{HeaderMap, HeaderName, Method, StatusCode};

/// The next request. It never has a body.
#[derive(Clone, Debug)]
pub struct RedirectDecision {
    pub target: ReviewedTarget,
    pub headers: HeaderMap,
    pub method: Method,
}

#[derive(Clone, Debug)]
pub struct RedirectPolicy {
    keep_headers: Vec<HeaderName>,
    max_redirects: u8,
}

/// Other responses with a Location header, for example 304, are like any other response.
pub(crate) fn is_followed(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

impl RedirectPolicy {
    pub fn new(config: &PolicyConfig) -> Self {
        Self {
            keep_headers: config.redirect_keep_headers.clone(),
            max_redirects: config.max_redirects,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn review(
        &self,
        current: &ReviewedTarget,
        status: StatusCode,
        location: &str,
        mut headers: HeaderMap,
        method: Method,
        has_body: bool,
        completed_hops: u8,
    ) -> Result<RedirectDecision, PolicyError> {
        if completed_hops >= self.max_redirects {
            return Err(policy_error(
                PolicyCode::TooManyRedirects,
                "redirect hop limit exceeded",
            ));
        }
        let method = match status {
            StatusCode::SEE_OTHER if method != Method::HEAD => Method::GET,
            StatusCode::SEE_OTHER => method,
            StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND if method == Method::POST => {
                Method::GET
            }
            _ if has_body => {
                return Err(policy_error(
                    PolicyCode::BodyNotReplayable,
                    "redirect requires a replayable request body",
                ));
            }
            _ => method,
        };
        let target = resolve_redirect(current, location)?;
        if current.url.scheme() == "https" && target.url.scheme() == "http" {
            return Err(policy_error(
                PolicyCode::HttpsDowngrade,
                "HTTPS redirects may not downgrade to HTTP",
            ));
        }
        if target.url.origin() != current.url.origin() {
            headers = keep_for_other_origin(headers, &self.keep_headers);
        }
        Ok(RedirectDecision {
            target,
            headers,
            method,
        })
    }
}
