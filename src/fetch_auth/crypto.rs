use super::types::{AuthError, AuthErrorKind};
use ring::hmac;

pub(crate) const MIN_SIGNING_KEY_BYTES: usize = 32;

/// Signs with HMAC-SHA256.
#[derive(Clone, Debug)]
pub(super) struct SigningKey(hmac::Key);

impl SigningKey {
    pub(super) fn new(key: impl AsRef<[u8]>) -> Result<Self, AuthError> {
        let key = key.as_ref();
        if key.len() < MIN_SIGNING_KEY_BYTES {
            return Err(AuthError::new(AuthErrorKind::InvalidSigningKey));
        }
        Ok(Self(hmac::Key::new(hmac::HMAC_SHA256, key)))
    }

    pub(super) fn sign(&self, message: &[u8]) -> [u8; 32] {
        let signature = hmac::sign(&self.0, message);
        signature.as_ref().try_into().expect("SHA-256 has 32 bytes")
    }

    /// Takes the same time for every wrong signature.
    pub(super) fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), AuthError> {
        hmac::verify(&self.0, message, signature)
            .map_err(|_| AuthError::new(AuthErrorKind::InvalidSignature))
    }
}

pub(crate) fn constant_time_eq(expected: &[u8], supplied: &[u8]) -> bool {
    let mut difference = expected.len() ^ supplied.len();
    for (index, expected_byte) in expected.iter().copied().enumerate() {
        difference |= usize::from(expected_byte ^ supplied.get(index).copied().unwrap_or_default());
    }
    difference == 0
}
