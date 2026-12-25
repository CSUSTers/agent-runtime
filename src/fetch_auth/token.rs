use super::{
    crypto::SigningKey,
    types::{
        AuthError, AuthErrorKind, BrokerAuthCaps, CommandIdentity, EffectiveLimits, FetchClaims,
        VerifiedClaims, duration_seconds, unix_seconds,
    },
};
use crate::{fetch_policy::PUBLIC_POLICY, fetch_protocol::SecretString};
use data_encoding::BASE64URL_NOPAD;
use serde::{Serialize, de::DeserializeOwned};
use std::time::SystemTime;

/// An older broker ignores a policy that it does not know and allows everything. It rejects the
/// second version, so a token with a policy never has the first one.
pub(crate) const PUBLIC_TOKEN_VERSION: u16 = 1;
pub(crate) const POLICY_TOKEN_VERSION: u16 = 2;
/// `{"alg":"HS256","typ":"JWT"}`
const HEADER: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9";

impl SigningKey {
    /// Returns a JSON web token.
    pub(crate) fn issue_token(&self, claims: &impl Serialize) -> SecretString {
        let claims = serde_json::to_vec(claims).expect("claims are plain data");
        let signed = format!("{HEADER}.{}", BASE64URL_NOPAD.encode(&claims));
        let signature = BASE64URL_NOPAD.encode(&self.sign(signed.as_bytes()));
        SecretString::new(format!("{signed}.{signature}"))
    }

    /// Returns the claims. The caller has to check whether they have expired.
    pub(crate) fn verify_token<T: DeserializeOwned>(&self, token: &str) -> Result<T, AuthError> {
        let malformed = || AuthError::new(AuthErrorKind::MalformedToken);
        let (signed, signature) = token.rsplit_once('.').ok_or_else(malformed)?;
        let signature = BASE64URL_NOPAD
            .decode(signature.as_bytes())
            .map_err(|_| AuthError::new(AuthErrorKind::InvalidSignature))?;
        self.verify(signed.as_bytes(), &signature)?;

        let claims = signed
            .strip_prefix(HEADER)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|claims| BASE64URL_NOPAD.decode(claims.as_bytes()).ok())
            .ok_or_else(malformed)?;
        serde_json::from_slice(&claims).map_err(|_| malformed())
    }
}

#[derive(Debug)]
pub struct TokenIssuer {
    signing_key: SigningKey,
}

impl TokenIssuer {
    pub fn new(signing_key: impl AsRef<[u8]>) -> Result<Self, AuthError> {
        Ok(Self {
            signing_key: SigningKey::new(signing_key)?,
        })
    }

    pub fn issue(&self, claims: &FetchClaims) -> SecretString {
        self.signing_key.issue_token(claims)
    }
}

#[derive(Debug)]
pub struct TokenVerifier {
    signing_key: SigningKey,
    caps: BrokerAuthCaps,
}

impl TokenVerifier {
    pub fn new(signing_key: impl AsRef<[u8]>, caps: BrokerAuthCaps) -> Result<Self, AuthError> {
        Ok(Self {
            signing_key: SigningKey::new(signing_key)?,
            caps,
        })
    }

    pub fn verify(
        &self,
        token: &SecretString,
        now: SystemTime,
    ) -> Result<VerifiedClaims, AuthError> {
        let claims = self.signing_key.verify_token(token.expose_secret())?;
        self.validate_claims(claims, now)
    }

    fn validate_claims(
        &self,
        claims: FetchClaims,
        now: SystemTime,
    ) -> Result<VerifiedClaims, AuthError> {
        let now = unix_seconds(now)?;
        if claims.expires_at_unix <= now {
            return Err(AuthError::new(AuthErrorKind::Expired));
        }
        let latest_issued_at = now.saturating_add(duration_seconds(self.caps.max_future_iat));
        if claims.issued_at_unix > latest_issued_at {
            return Err(AuthError::new(AuthErrorKind::IssuedInFuture));
        }
        let policy = match (claims.protocol_version, &claims.policy) {
            (PUBLIC_TOKEN_VERSION, None) => PUBLIC_POLICY.to_string(),
            (POLICY_TOKEN_VERSION, Some(policy)) => policy.clone(),
            (PUBLIC_TOKEN_VERSION | POLICY_TOKEN_VERSION, _) => {
                return Err(AuthError::new(AuthErrorKind::MalformedToken));
            }
            _ => return Err(AuthError::new(AuthErrorKind::ProtocolVersionMismatch)),
        };
        if claims.policy_version != self.caps.policy_version {
            return Err(AuthError::new(AuthErrorKind::PolicyVersionMismatch));
        }

        Ok(VerifiedClaims {
            identity: CommandIdentity::from_claims(&claims),
            effective_limits: self.caps.limits.min(&EffectiveLimits::from(&claims)),
            policy,
            claims,
        })
    }
}
