//! The runtime and the broker can have different versions, so what they sign must stay the same.
//! The expected values come from the HMAC and base64 modules of Python.

use agent_runtime::fetch_auth::{EffectiveLimits, FetchClaims, ProbeAuthenticator, TokenIssuer};

const KEY: &[u8] = b"a sufficiently long test signing key";

fn claims(policy: Option<&str>) -> FetchClaims {
    FetchClaims {
        protocol_version: if policy.is_some() { 2 } else { 1 },
        policy: policy.map(ToString::to_string),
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

#[test]
fn the_same_claims_give_the_same_token() {
    // The second key is longer than a block of the hash function.
    for (key, policy, expected) in [
        (
            KEY,
            None,
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.\
             eyJwcm90b2NvbF92ZXJzaW9uIjoxLCJwb2xpY3lfdmVyc2lvbiI6InBvbGljeS12MSIsIm5hbWVzcGFjZSI6\
             Im5hbWVzcGFjZS1hIiwicnVuX2lkIjoicnVuLWEiLCJjb21tYW5kX2lkIjoiY29tbWFuZC1hIiwiaXNzdWVk\
             X2F0X3VuaXgiOjEwMDAsImV4cGlyZXNfYXRfdW5peCI6MTA2MCwibWF4X2NvbmN1cnJlbmN5IjoyLCJtYXhf\
             cmVxdWVzdHMiOjIwLCJtYXhfcmVxdWVzdF9ieXRlcyI6ODM4ODYwOCwibWF4X3Jlc3BvbnNlX2J5dGVzIjoz\
             MzU1NDQzMn0.\
             bgb5FHH4vKX3cL2pE2EZrbgmmaTM_zRaEbnnxL9i8ic",
        ),
        (
            &[b'k'; 100][..],
            Some("github"),
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.\
             eyJwcm90b2NvbF92ZXJzaW9uIjoyLCJwb2xpY3kiOiJnaXRodWIiLCJwb2xpY3lfdmVyc2lvbiI6InBvbGlj\
             eS12MSIsIm5hbWVzcGFjZSI6Im5hbWVzcGFjZS1hIiwicnVuX2lkIjoicnVuLWEiLCJjb21tYW5kX2lkIjoi\
             Y29tbWFuZC1hIiwiaXNzdWVkX2F0X3VuaXgiOjEwMDAsImV4cGlyZXNfYXRfdW5peCI6MTA2MCwibWF4X2Nv\
             bmN1cnJlbmN5IjoyLCJtYXhfcmVxdWVzdHMiOjIwLCJtYXhfcmVxdWVzdF9ieXRlcyI6ODM4ODYwOCwibWF4\
             X3Jlc3BvbnNlX2J5dGVzIjozMzU1NDQzMn0.\
             Ku2r_380GeIqZ8THDZvBrQSZi-cokRo-M4VPLhack-A",
        ),
    ] {
        let token = TokenIssuer::new(key).unwrap().issue(&claims(policy));
        assert_eq!(token.expose_secret(), expected);
    }
}

#[test]
fn the_same_probe_gives_the_same_signatures() {
    let hex = |mac: [u8; 32]| mac.map(|byte| format!("{byte:02x}")).concat();
    let authenticator = ProbeAuthenticator::new(KEY).unwrap();
    let probe = authenticator.create_probe(1, "policy-v1", [7; 16]);
    assert_eq!(
        hex(probe.mac),
        "78f4fc7c80b4b800914bba4130bc25842f5d02ad6307328144a24e3de2d7e1e1"
    );
    let ready = authenticator.create_ready(&probe, EffectiveLimits::from(&claims(None)));
    assert_eq!(
        hex(ready.mac),
        "a60fb76264afa0e2d41c48f66e16eb91cc820706911842768144294592c1898b"
    );
}
