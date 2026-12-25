use super::super::{
    BrokerState,
    stream::{ContentEncoding, FrameWriter, forward_response_body},
};
use super::{
    attempt::{FetchedResponse, cancel_frame},
    outcome::{AuditProgress, CompletedRequest, Failure, protocol_failure, stream_failure},
};
use crate::{
    fetch_policy::{BudgetTracker, PolicyRules},
    fetch_protocol::{BrokerFrame, FETCH_PROTOCOL_VERSION, FetchResponseHead, FrameReader},
};
use http::{HeaderMap, Method, header};
use tokio::io::{AsyncRead, AsyncWrite};

pub(super) async fn forward_response<R, C, Reader, Writer>(
    state: &BrokerState<R, C>,
    reader: &mut FrameReader<Reader>,
    writer: &mut FrameWriter<Writer>,
    response: FetchedResponse,
    rules: &PolicyRules,
    audit_progress: &AuditProgress,
) -> Result<CompletedRequest, Failure>
where
    Reader: AsyncRead + Unpin,
    Writer: AsyncWrite + Unpin,
{
    let reviewed_headers = review_response_headers(state, &response, rules)?;
    let head = BrokerFrame::ResponseHead(FetchResponseHead {
        protocol_version: FETCH_PROTOCOL_VERSION,
        status: response.response.status.as_u16(),
        reason: response.response.reason.clone(),
        headers: reviewed_headers.forwarded,
    });
    writer.send(&head).await.map_err(protocol_failure)?;
    let forward = forward_response_body(
        response.response.body,
        reviewed_headers.encoding,
        reviewed_headers.budgets,
        audit_progress.response_progress(),
        writer,
    );
    let decoded_bytes = tokio::select! {
        result = forward => result.map_err(stream_failure)?,
        frame = reader.client_frame() => return Err(cancel_frame(frame)),
    };
    Ok(CompletedRequest { decoded_bytes })
}

fn review_response_headers<R, C>(
    state: &BrokerState<R, C>,
    fetched: &FetchedResponse,
    rules: &PolicyRules,
) -> Result<ReviewedResponseHeaders, Failure> {
    let mut policy = state.config.policy_config();
    policy.response_decoded_bytes = policy.response_decoded_bytes.min(fetched.max_response);
    let mut budgets = BudgetTracker::new(policy);
    let head_only = fetched.method == Method::HEAD;
    let encoding = if head_only {
        None
    } else {
        known_encoding(&fetched.response.headers)
    };
    let mut forwarded = Vec::new();
    for (name, value) in &fetched.response.headers {
        let value = String::from_utf8_lossy(value.as_bytes());
        budgets.record_response_header(name.as_str(), &value)?;
        if *name == header::SET_COOKIE && rules.hides_cookies() {
            continue;
        }
        // The body is sent on in frames and decoded, so these would describe something else.
        let obsolete = match *name {
            header::CONNECTION | header::TRANSFER_ENCODING => true,
            header::CONTENT_LENGTH => !head_only,
            header::CONTENT_ENCODING => encoding.is_some(),
            _ => false,
        };
        if !obsolete {
            forwarded.push((name.as_str().to_string(), value.into_owned()));
        }
    }
    Ok(ReviewedResponseHeaders {
        forwarded,
        encoding,
        budgets,
    })
}

/// The one encoding of the body, or `None` if there is none or the client has to decode it.
fn known_encoding(headers: &HeaderMap) -> Option<ContentEncoding> {
    let mut known = None;
    for value in headers.get_all(header::CONTENT_ENCODING) {
        for encoding in value.to_str().ok()?.split(',') {
            let encoding = match encoding.trim().to_ascii_lowercase().as_str() {
                "" | "identity" => continue,
                "gzip" | "x-gzip" => ContentEncoding::Gzip,
                "deflate" => ContentEncoding::Deflate,
                "br" => ContentEncoding::Brotli,
                _ => return None,
            };
            if known.replace(encoding).is_some() {
                return None;
            }
        }
    }
    known
}

struct ReviewedResponseHeaders {
    forwarded: Vec<(String, String)>,
    encoding: Option<ContentEncoding>,
    budgets: BudgetTracker,
}
