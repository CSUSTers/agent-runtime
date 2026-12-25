use agent_runtime::{
    config::FetchClaimLimits,
    fetch_auth::{BrokerAuthCaps, EffectiveLimits, TokenVerifier},
    fetch_protocol::FETCH_PROTOCOL_VERSION,
    runtime_fetch_proxy::RuntimeFetchProxy,
    runtime_security::{IssuedFetchCommand, RuntimeFetchSecurity, SHELL_PATH},
    workspace_budget::WorkspaceBudget,
};
use std::{
    fs,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::tempdir;

#[path = "runtime_security/readiness.rs"]
mod readiness;

const KEY: &[u8] = b"a sufficiently long runtime security test key";

fn limits() -> FetchClaimLimits {
    FetchClaimLimits {
        protocol_version: FETCH_PROTOCOL_VERSION,
        policy_version: "policy-v1".to_string(),
        max_concurrency: 2,
        max_requests: 20,
        max_request_bytes: 8 * 1024 * 1024,
        max_response_bytes: 32 * 1024 * 1024,
    }
}

fn verifier() -> TokenVerifier {
    TokenVerifier::new(
        KEY,
        BrokerAuthCaps {
            policy_version: "policy-v1".to_string(),
            limits: EffectiveLimits {
                max_concurrency: 2,
                max_requests: 20,
                max_request_bytes: 8 * 1024 * 1024,
                max_response_bytes: 32 * 1024 * 1024,
            },
            max_future_iat: Duration::from_secs(5),
        },
    )
    .unwrap()
}

fn issue(
    security: &RuntimeFetchSecurity,
    namespace: &str,
    run_id: &str,
    command_id: &str,
    now: SystemTime,
) -> IssuedFetchCommand {
    security
        .issue_for_command(
            namespace,
            run_id,
            command_id.to_string(),
            "public",
            Duration::from_secs(7),
            now,
        )
        .unwrap()
}

#[test]
fn command_tokens_bind_identity_caps_and_effective_timeout() {
    let security =
        RuntimeFetchSecurity::new("/run/agent-fetch/broker.sock", KEY, limits()).unwrap();
    let now = UNIX_EPOCH + Duration::from_secs(2_000_000);

    let first = issue(&security, "namespace-a", "run-a", "command-a", now);
    let second = issue(&security, "namespace-a", "run-a", "command-b", now);
    let other_run = issue(&security, "namespace-a", "run-b", "command-a", now);
    let other_namespace = issue(&security, "namespace-b", "run-a", "command-a", now);

    assert_eq!(
        first.claims.expires_at_unix - first.claims.issued_at_unix,
        17
    );
    assert_ne!(first.token.expose_secret(), second.token.expose_secret());
    assert_ne!(first.token.expose_secret(), other_run.token.expose_secret());
    assert_ne!(
        first.token.expose_secret(),
        other_namespace.token.expose_secret()
    );
    assert_eq!(first.claims.namespace, "namespace-a");
    assert_eq!(first.claims.run_id, "run-a");
    assert_eq!(first.claims.command_id, "command-a");
    assert_eq!(first.claims.max_concurrency, 2);
    assert_eq!(first.claims.max_requests, 20);
    assert_eq!(first.claims.max_request_bytes, 8 * 1024 * 1024);
    assert_eq!(first.claims.max_response_bytes, 32 * 1024 * 1024);
    verifier()
        .verify(&first.token, now + Duration::from_secs(1))
        .unwrap();
}

/// An older broker accepts the first version only and does not know policies.
#[test]
fn only_a_token_with_a_policy_has_the_second_version() {
    let security =
        RuntimeFetchSecurity::new("/run/agent-fetch/broker.sock", KEY, limits()).unwrap();
    let claims = |policy| {
        let timeout = Duration::from_secs(7);
        let issued = security
            .issue_for_command(
                "namespace",
                "run",
                "command".to_string(),
                policy,
                timeout,
                SystemTime::now(),
            )
            .unwrap();
        serde_json::to_value(issued.claims).unwrap()
    };
    let public = claims("public");
    assert_eq!(public["protocol_version"], 1);
    assert!(public.get("policy").is_none());
    let named = claims("github");
    assert_eq!(named["protocol_version"], 2);
    assert_eq!(named["policy"], "github");
}

#[test]
fn shell_environment_contains_only_control_fd_capability() {
    let root = tempdir().unwrap();
    let proxy = RuntimeFetchProxy::disabled(WorkspaceBudget::new(root.path(), 1024).unwrap());

    assert_eq!(
        proxy.shell_environment(),
        [
            ("PATH", SHELL_PATH),
            ("HOME", "/tmp"),
            ("AGENT_FETCH_CONTROL_FD", "4"),
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
    );
}

#[test]
fn logical_workspace_limit_reserves_replacement_delta_before_mutation() {
    let root = tempdir().unwrap();
    let file = root.path().join("note.txt");
    fs::write(&file, b"old-value").unwrap();
    let budget = WorkspaceBudget::new(root.path(), 10).unwrap();

    let mut replacement = budget.begin_replace(&file).unwrap();
    let error = replacement.reserve_total(11).unwrap_err();
    assert_eq!(fs::read(&file).unwrap(), b"old-value");
    assert!(error.to_string().contains("workspace capacity"));
    drop(replacement);

    let mut reservation = budget.begin_replace(&file).unwrap();
    reservation.reserve_total(10).unwrap();
    reservation
        .commit(|| fs::write(&file, b"new-value!"))
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"new-value!");
}

#[test]
fn concurrent_reservations_cannot_overcommit_workspace_limit() {
    let root = tempdir().unwrap();
    let budget = WorkspaceBudget::new(root.path(), 10).unwrap();
    let first = budget
        .reserve_replace(root.path().join("first"), 7)
        .unwrap();

    assert!(
        budget
            .reserve_replace(root.path().join("second"), 4)
            .is_err()
    );
    drop(first);
    assert!(
        budget
            .reserve_replace(root.path().join("second"), 4)
            .is_ok()
    );
}

#[test]
fn shared_old_file_delta_is_reserved_once_under_concurrency() {
    let root = tempdir().unwrap();
    let file = root.path().join("shared");
    fs::write(&file, b"12345678").unwrap();
    let budget = WorkspaceBudget::new(root.path(), 14).unwrap();
    let mut first = budget.begin_replace(&file).unwrap();
    first.reserve_total(12).unwrap();

    assert!(budget.begin_replace(&file).is_err());
    drop(first);
    let mut second = budget.begin_replace(&file).unwrap();
    second.reserve_total(14).unwrap();
}

#[test]
fn incremental_replace_does_not_double_count_its_adjacent_temporary_file() {
    let root = tempdir().unwrap();
    let destination = root.path().join("result");
    let temporary = root.path().join(".result.tmp");
    let budget = WorkspaceBudget::new(root.path(), 10).unwrap();
    let mut reservation = budget.begin_replace(&destination).unwrap();
    reservation.reserve_total(5).unwrap();
    fs::write(&temporary, b"12345").unwrap();

    reservation.reserve_total(10).unwrap();
    fs::write(&temporary, b"1234567890").unwrap();
    reservation
        .commit(|| fs::rename(&temporary, &destination))
        .unwrap();
    assert_eq!(fs::metadata(destination).unwrap().len(), 10);
}

#[test]
fn underlying_filesystem_capacity_is_checked_before_mutation() {
    let root = tempdir().unwrap();
    let file = root.path().join("note.txt");
    fs::write(&file, b"stable").unwrap();
    let budget =
        WorkspaceBudget::with_capacity_probe(root.path(), 1_024, Arc::new(|_| Ok(0))).unwrap();

    let error = budget.reserve_replace(&file, 7).unwrap_err();
    assert_eq!(fs::read(&file).unwrap(), b"stable");
    assert!(error.to_string().contains("filesystem capacity"));

    // Replacing an existing file still requires free space for the full temporary file
    let tight =
        WorkspaceBudget::with_capacity_probe(root.path(), 1_024, Arc::new(|_| Ok(3))).unwrap();
    let temp_err = tight.reserve_replace(&file, 6).unwrap_err();
    assert!(temp_err.to_string().contains("filesystem capacity"));
}

#[cfg(unix)]
#[test]
fn workspace_budget_excludes_runtime_jails_and_tolerates_unreadable_sibling_dir() {
    use std::os::unix::fs::PermissionsExt as _;

    let root = tempdir().unwrap();
    let jails = root.path().join(".runtime-jails/ns-a/cmd-1");
    fs::create_dir_all(&jails).unwrap();
    fs::write(jails.join("huge.bin"), vec![0_u8; 64]).unwrap();

    let locked = root.path().join("ns-a/locked");
    fs::create_dir_all(&locked).unwrap();
    fs::write(locked.join("secret.txt"), b"x").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let budget = WorkspaceBudget::new(root.path(), 16).unwrap();
    let res = budget.reserve_replace(root.path().join("ns-b/ok.txt"), 12);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(res.is_ok(), "unexpected budget error: {res:?}");
}

#[test]
fn token_and_security_debug_output_never_contains_secrets() {
    let security =
        RuntimeFetchSecurity::new("/run/agent-fetch/broker.sock", KEY, limits()).unwrap();
    let issued = issue(
        &security,
        "namespace",
        "run",
        "command",
        UNIX_EPOCH + Duration::from_secs(5_000_000),
    );

    assert!(!format!("{security:?}").contains(std::str::from_utf8(KEY).unwrap()));
    assert!(!format!("{issued:?}").contains(issued.token.expose_secret()));
}
