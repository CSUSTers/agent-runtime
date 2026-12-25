use super::{outcome::Failure, outcome::protocol_io, reject};
use crate::{
    fetch_auth::{AuthError, AuthErrorKind, EffectiveLimits, VerifiedClaims},
    fetch_broker::{BrokerError, BrokerState, PeerCred, log, stream::FrameWriter},
    fetch_protocol::{
        BrokerFrame, ClientFrame, FETCH_PROTOCOL_VERSION, FetchCredentials, FrameReader,
        SecretString,
    },
};
use std::{sync::atomic::Ordering, time::SystemTime};
use tokio::io::{AsyncRead, AsyncWrite};

const WRONG_PEER: &str = "the runtime has another UID or GID than the broker expects";

/// Returns `None` if no request follows, after a probe or a rejection.
pub(super) async fn authenticate<Reader, Writer, R, C>(
    reader: &mut FrameReader<Reader>,
    writer: &mut FrameWriter<Writer>,
    peer: PeerCred,
    state: &BrokerState<R, C>,
) -> Result<Option<(Box<VerifiedClaims>, FetchCredentials)>, BrokerError>
where
    Reader: AsyncRead + Unpin,
    Writer: AsyncWrite + Unpin,
{
    if peer.uid != state.config.peer_uid || peer.gid != state.config.peer_gid {
        log::event(
            "authentication failed",
            format_args!(
                "a process with UID {} and GID {} connected, expected {} and {}",
                peer.uid, peer.gid, state.config.peer_uid, state.config.peer_gid
            ),
        );
        reject(writer, Failure::Auth(WRONG_PEER)).await?;
        return Ok(None);
    }
    match reader.client_frame().await {
        Ok(ClientFrame::Probe(probe)) => {
            serve_probe(writer, probe, state).await?;
            return Ok(None);
        }
        Ok(ClientFrame::Hello(_)) => {}
        _ => {
            reject(writer, Failure::Protocol).await?;
            return Ok(None);
        }
    }
    writer
        .send(&BrokerFrame::Hello(crate::fetch_protocol::BrokerHello {
            protocol_version: FETCH_PROTOCOL_VERSION,
        }))
        .await
        .map_err(protocol_io)?;
    let auth = match reader.client_frame().await {
        Ok(ClientFrame::Auth(auth)) => auth,
        _ => {
            reject(writer, Failure::Protocol).await?;
            return Ok(None);
        }
    };
    let claims = match verify_token(state, &auth.token) {
        Ok(claims) => claims,
        Err(error) => {
            log::event("authentication failed", &error);
            reject(writer, Failure::Auth(error.message())).await?;
            return Ok(None);
        }
    };
    let lower = claims
        .effective_limits
        .lower_than(&EffectiveLimits::from(&claims.claims));
    if !lower.is_empty() && !state.lower_limits_logged.swap(true, Ordering::Relaxed) {
        log::line(format_args!("the lower limit applies: {lower}"));
    }
    writer
        .send(&BrokerFrame::Authenticated)
        .await
        .map_err(protocol_io)?;
    Ok(Some((Box::new(claims), auth.credentials)))
}

fn verify_token<R, C>(
    state: &BrokerState<R, C>,
    token: &SecretString,
) -> Result<VerifiedClaims, AuthError> {
    let now = SystemTime::now();
    let mut result = Err(AuthError::new(AuthErrorKind::InvalidSignature));
    for key in &state.keys {
        result = key.verifier.verify(token, now);
        if !matches!(&result, Err(error) if error.kind() == AuthErrorKind::InvalidSignature) {
            break;
        }
    }
    result
}

async fn serve_probe<W, R, C>(
    writer: &mut FrameWriter<W>,
    probe: crate::fetch_protocol::FetchProbe,
    state: &BrokerState<R, C>,
) -> Result<(), BrokerError>
where
    W: AsyncWrite + Unpin,
{
    // Nobody without the key learns more than that.
    let signed_with = state
        .keys
        .iter()
        .find(|key| key.probe_authenticator.verify_probe(&probe).is_ok());
    let Some(key) = signed_with else {
        let error = AuthError::new(AuthErrorKind::InvalidSignature);
        log::event("authentication failed", &error);
        return reject(writer, Failure::Auth(error.message())).await;
    };
    if probe.policy_version != state.config.policy_version {
        let error = AuthError::new(AuthErrorKind::PolicyVersionMismatch);
        log::event("authentication failed", &error);
        return reject(writer, Failure::Auth(error.message())).await;
    }
    if state.audit.check().await.is_err() {
        return reject(writer, Failure::Audit).await;
    }
    // The runtime only knows the key that it has signed the probe with.
    let ready = key
        .probe_authenticator
        .create_ready(&probe, state.config.auth_caps().limits);
    writer
        .send(&BrokerFrame::Ready(ready))
        .await
        .map_err(protocol_io)
}
