use agent_runtime::fetch_auth::{
    AuthErrorKind, BrokerAuthCaps, CommandIdentity, EffectiveLimits, FetchClaims, QuotaErrorKind,
    QuotaRegistry, TokenIssuer, TokenVerifier,
};
use agent_runtime::fetch_protocol::SecretString;
use std::time::{Duration, UNIX_EPOCH};

const SIGNING_KEY: &[u8] = b"a sufficiently long test signing key";

fn claims() -> FetchClaims {
    FetchClaims {
        protocol_version: 1,
        policy: None,
        policy_version: "policy-v1".to_string(),
        namespace: "namespace-a".to_string(),
        run_id: "run-a".to_string(),
        command_id: "command-a".to_string(),
        issued_at_unix: 1_000,
        expires_at_unix: 1_060,
        max_concurrency: 2,
        max_requests: 20,
        max_request_bytes: 8 * 1024 * 1024,
        max_response_bytes: 32 * 1024 * 1024,
    }
}

fn caps() -> BrokerAuthCaps {
    BrokerAuthCaps {
        policy_version: "policy-v1".to_string(),
        limits: EffectiveLimits {
            max_concurrency: 2,
            max_requests: 20,
            max_request_bytes: 8 * 1024 * 1024,
            max_response_bytes: 32 * 1024 * 1024,
        },
        max_future_iat: Duration::from_secs(5),
    }
}

fn at(seconds: u64) -> std::time::SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn verifier() -> TokenVerifier {
    TokenVerifier::new(SIGNING_KEY, caps()).unwrap()
}

fn verified_claims() -> agent_runtime::fetch_auth::VerifiedClaims {
    let issuer = TokenIssuer::new(SIGNING_KEY).unwrap();
    verifier()
        .verify(&issuer.issue(&claims()), at(1_001))
        .unwrap()
}

#[test]
fn token_round_trip_binds_identity_and_rejects_tampering() {
    let issuer = TokenIssuer::new(SIGNING_KEY).unwrap();
    let verifier = verifier();
    let token = issuer.issue(&claims());
    let verified = verifier.verify(&token, at(1_001)).unwrap();
    assert_eq!(verified.claims, claims());
    assert_eq!(
        verified.identity,
        CommandIdentity::new("namespace-a", "run-a", "command-a")
    );

    let mut tampered = token.expose_secret().to_string();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    let error = verifier
        .verify(&SecretString::new(tampered), at(1_001))
        .unwrap_err();
    assert_eq!(error.kind(), AuthErrorKind::InvalidSignature);
}

#[test]
fn issued_tokens_use_canonical_unpadded_base64url() {
    let token = TokenIssuer::new(SIGNING_KEY).unwrap().issue(&claims());
    let parts: Vec<_> = token.expose_secret().split('.').collect();

    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0], "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9");
    assert!(parts.iter().all(|part| !part.contains('=')));
}

#[test]
fn expired_token_is_rejected() {
    let issuer = TokenIssuer::new(SIGNING_KEY).unwrap();
    let mut expired = claims();
    expired.expires_at_unix = 1_001;

    let error = verifier()
        .verify(&issuer.issue(&expired), at(1_001))
        .unwrap_err();
    assert_eq!(error.kind(), AuthErrorKind::Expired);
}

#[test]
fn future_issued_at_is_rejected() {
    let issuer = TokenIssuer::new(SIGNING_KEY).unwrap();
    let mut future = claims();
    future.issued_at_unix = 1_007;

    let error = verifier()
        .verify(&issuer.issue(&future), at(1_001))
        .unwrap_err();
    assert_eq!(error.kind(), AuthErrorKind::IssuedInFuture);
}

#[test]
fn protocol_and_policy_mismatches_are_rejected() {
    let issuer = TokenIssuer::new(SIGNING_KEY).unwrap();
    let mut protocol_mismatch = claims();
    protocol_mismatch.protocol_version = 3;
    let error = verifier()
        .verify(&issuer.issue(&protocol_mismatch), at(1_001))
        .unwrap_err();
    assert_eq!(error.kind(), AuthErrorKind::ProtocolVersionMismatch);

    let mut policy_mismatch = claims();
    policy_mismatch.policy_version = "policy-v2".to_string();
    let error = verifier()
        .verify(&issuer.issue(&policy_mismatch), at(1_001))
        .unwrap_err();
    assert_eq!(error.kind(), AuthErrorKind::PolicyVersionMismatch);
}

#[test]
fn a_token_with_a_policy_needs_the_second_version() {
    let issuer = TokenIssuer::new(SIGNING_KEY).unwrap();
    let verify = |version, policy: Option<&str>| {
        let mut claims = claims();
        claims.protocol_version = version;
        claims.policy = policy.map(ToString::to_string);
        let verified = verifier().verify(&issuer.issue(&claims), at(1_001));
        verified
            .map(|verified| verified.policy)
            .map_err(|error| error.kind())
    };
    assert_eq!(verify(1, None).unwrap(), "public");
    assert_eq!(verify(2, Some("github")).unwrap(), "github");
    // An older broker would allow everything if it accepted this one.
    assert_eq!(
        verify(1, Some("github")),
        Err(AuthErrorKind::MalformedToken)
    );
    assert_eq!(verify(2, None), Err(AuthErrorKind::MalformedToken));
}

#[test]
fn each_claim_above_a_broker_cap_is_lowered_to_it() {
    let issuer = TokenIssuer::new(SIGNING_KEY).unwrap();
    let mut over_concurrency = claims();
    over_concurrency.max_concurrency = 3;
    let mut over_requests = claims();
    over_requests.max_requests = 21;
    let mut over_request_bytes = claims();
    over_request_bytes.max_request_bytes += 1;
    let mut over_response_bytes = claims();
    over_response_bytes.max_response_bytes += 1;

    for oversized in [
        over_concurrency,
        over_requests,
        over_request_bytes,
        over_response_bytes,
    ] {
        let verified = verifier()
            .verify(&issuer.issue(&oversized), at(1_001))
            .unwrap();
        assert_eq!(verified.effective_limits, caps().limits);
    }
}

#[test]
fn lower_claims_are_the_effective_limits() {
    let issuer = TokenIssuer::new(SIGNING_KEY).unwrap();
    let mut lower = claims();
    lower.max_concurrency = 1;
    lower.max_requests = 10;
    lower.max_request_bytes = 1024;
    lower.max_response_bytes = 2048;

    let verified = verifier().verify(&issuer.issue(&lower), at(1_001)).unwrap();
    assert_eq!(verified.effective_limits.max_concurrency, 1);
    assert_eq!(verified.effective_limits.max_requests, 10);
    assert_eq!(verified.effective_limits.max_request_bytes, 1024);
    assert_eq!(verified.effective_limits.max_response_bytes, 2048);
}

#[test]
fn quota_denies_the_twenty_first_request() {
    let registry = QuotaRegistry::new(Duration::from_secs(10));
    let claims = verified_claims();
    for _ in 0..20 {
        drop(registry.acquire_at(&claims, at(1_001)).unwrap());
    }

    let error = registry.acquire_at(&claims, at(1_001)).unwrap_err();
    assert_eq!(error.kind(), QuotaErrorKind::RequestLimitReached);
}

#[test]
fn quota_denies_a_third_concurrent_request_and_lease_drop_releases_capacity() {
    let registry = QuotaRegistry::new(Duration::from_secs(10));
    let claims = verified_claims();
    let first = registry.acquire_at(&claims, at(1_001)).unwrap();
    let second = registry.acquire_at(&claims, at(1_001)).unwrap();
    assert_eq!((first.requests_used(), first.concurrent_requests()), (1, 1));
    assert_eq!(
        (second.requests_used(), second.concurrent_requests()),
        (2, 2)
    );

    let error = registry.acquire_at(&claims, at(1_001)).unwrap_err();
    assert_eq!(error.kind(), QuotaErrorKind::ConcurrencyLimitReached);

    drop(first);
    let replacement = registry.acquire_at(&claims, at(1_001)).unwrap();
    assert_eq!(replacement.requests_used(), 3);
    assert_eq!(replacement.concurrent_requests(), 2);
    drop(replacement);
    drop(second);
}

#[test]
fn token_secrets_do_not_appear_in_debug_or_errors() {
    let secret = "a sufficiently long test signing key";
    let issuer = TokenIssuer::new(secret).unwrap();
    let verifier = verifier();
    let error = verifier
        .verify(&SecretString::new("invalid"), at(1_001))
        .unwrap_err();

    assert!(!format!("{issuer:?}").contains(secret));
    assert!(!format!("{verifier:?}").contains(secret));
    assert!(!format!("{error:?}").contains(secret));
    assert!(!error.to_string().contains(secret));
}
