use super::{
    crypto::SigningKey,
    types::{AuthError, EffectiveLimits},
};
use crate::fetch_protocol::{FetchProbe, FetchReady};

const PROBE_DOMAIN: &[u8] = b"agent-fetch-probe-v1\0";
const READY_DOMAIN: &[u8] = b"agent-fetch-ready-v1\0";

#[derive(Debug)]
pub struct ProbeAuthenticator {
    signing_key: SigningKey,
}

impl ProbeAuthenticator {
    pub fn new(signing_key: impl AsRef<[u8]>) -> Result<Self, AuthError> {
        Ok(Self {
            signing_key: SigningKey::new(signing_key)?,
        })
    }

    pub fn create_probe(
        &self,
        protocol_version: u16,
        policy_version: &str,
        nonce: [u8; 16],
    ) -> FetchProbe {
        FetchProbe {
            protocol_version,
            policy_version: policy_version.to_string(),
            nonce,
            mac: self.signing_key.sign(&message(
                PROBE_DOMAIN,
                protocol_version,
                policy_version,
                &nonce,
            )),
        }
    }

    pub fn verify_probe(&self, probe: &FetchProbe) -> Result<(), AuthError> {
        let message = message(
            PROBE_DOMAIN,
            probe.protocol_version,
            &probe.policy_version,
            &probe.nonce,
        );
        self.signing_key.verify(&message, &probe.mac)
    }

    /// The limits are only information and not signed, so that a runtime that does not know them
    /// still accepts the answer.
    pub fn create_ready(&self, probe: &FetchProbe, limits: EffectiveLimits) -> FetchReady {
        FetchReady {
            protocol_version: probe.protocol_version,
            policy_version: probe.policy_version.clone(),
            nonce: probe.nonce,
            mac: self.signing_key.sign(&message(
                READY_DOMAIN,
                probe.protocol_version,
                &probe.policy_version,
                &probe.nonce,
            )),
            limits: Some(limits),
        }
    }

    pub fn verify_ready(&self, ready: &FetchReady) -> Result<(), AuthError> {
        let message = message(
            READY_DOMAIN,
            ready.protocol_version,
            &ready.policy_version,
            &ready.nonce,
        );
        self.signing_key.verify(&message, &ready.mac)
    }
}

fn message(
    domain: &[u8],
    protocol_version: u16,
    policy_version: &str,
    nonce: &[u8; 16],
) -> Vec<u8> {
    let policy = policy_version.as_bytes();
    let mut message = Vec::with_capacity(domain.len() + 2 + 8 + policy.len() + nonce.len());
    message.extend_from_slice(domain);
    message.extend_from_slice(&protocol_version.to_be_bytes());
    message.extend_from_slice(&(policy.len() as u64).to_be_bytes());
    message.extend_from_slice(policy);
    message.extend_from_slice(nonce);
    message
}
