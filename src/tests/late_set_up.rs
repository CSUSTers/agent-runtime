//! Bash that cannot be set up when the runtime starts.
use super::*;
use crate::self_check::{RecoverySchedule, maintain, set_up_later};
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);
const SHORT: Duration = Duration::from_millis(200);
/// Less than the attempts in these tests.
const SCHEDULE: RecoverySchedule = RecoverySchedule {
    first_delay: Duration::from_millis(5),
    max_delay: Duration::from_millis(10),
    max_attempts: 1,
};

fn failed(detail: impl ToString) -> BashHealth {
    BashHealth::unavailable("bash unavailable: test", detail.to_string())
}

fn state_without_bash() -> AppState {
    AppState {
        bash_sandbox: ResolvedSandbox::default(),
        command_supervisor: None,
        bash_health: failed("at startup"),
        ..test_state()
    }
}

#[tokio::test]
async fn bash_works_after_a_later_set_up() {
    let state = state_without_bash();
    let sandbox = test_state().bash_sandbox;
    let since = state.bash_health.failure().unwrap().1;
    let attempts = AtomicU32::new(0);

    let set_up = async || {
        assert!(!state.bash_health.is_ready());
        match attempts.fetch_add(1, Ordering::Relaxed) {
            0 => (ResolvedSandbox::default(), Err(failed("first attempt"))),
            1 => {
                let reason = state.bash_health.reason();
                assert_eq!(reason, "bash unavailable: test: first attempt");
                assert_eq!(state.bash_health.failure(), Some(("startup", since)));
                (ResolvedSandbox::default(), Err(failed("second attempt")))
            }
            _ => (sandbox.clone(), Ok(CommandSupervisor::test_direct())),
        }
    };
    timeout(LIMIT, set_up_later(&state, SCHEDULE, set_up))
        .await
        .unwrap();

    assert_eq!(attempts.into_inner(), 3);
    let app = app(state.clone());
    let (_, body) = call(&app, "/v1/bash", json!({"command": "echo works"})).await;
    assert_eq!(body["stdout"], "works\n");
    let (_, status) = get(&app, "/v1/status").await;
    assert_eq!(status["bash_ready"], true, "{status}");
    assert_eq!(status["bash_sandbox"], "none", "{status}");
    // The shutdown reaches the commands of this supervisor.
    state.supervisor().unwrap().shutdown().await;
    assert!(!state.bash_health.is_ready());
}

#[tokio::test]
async fn runtime_goes_on_when_bash_can_never_be_set_up() {
    let state = state_without_bash();
    let attempts = AtomicU32::new(0);

    let set_up = async || {
        let attempt = attempts.fetch_add(1, Ordering::Relaxed);
        (ResolvedSandbox::default(), Err(failed(attempt)))
    };
    let result = timeout(SHORT, set_up_later(&state, SCHEDULE, set_up)).await;

    assert!(result.is_err(), "there must be no end");
    let latest = attempts.into_inner() - 1;
    assert!(latest > SCHEDULE.max_attempts, "{latest}");
    let reason = state.bash_health.reason();
    assert_eq!(reason, format!("bash unavailable: test: {latest}"));
}

#[tokio::test]
async fn failed_check_after_a_later_set_up_is_repeated_without_an_end() {
    let state = state_without_bash();

    // This sandbox cannot start commands.
    let set_up = async || {
        let supervisor = CommandSupervisor::test_direct();
        (ResolvedSandbox::default(), Ok(supervisor))
    };
    timeout(LIMIT, set_up_later(&state, SCHEDULE, set_up))
        .await
        .unwrap();

    assert_eq!(state.bash_health.failure().unwrap().0, "self_check");
    let maintenance = timeout(SHORT, maintain(state, SCHEDULE)).await;
    assert!(maintenance.is_err(), "a restart would not help");
}

#[tokio::test]
async fn bash_that_works_or_is_disabled_is_not_set_up_again() {
    let disabled = AppState {
        bash_health: BashHealth::disabled(),
        ..state_without_bash()
    };
    for state in [test_state(), disabled] {
        let ready = state.bash_health.is_ready();
        let set_up = async || panic!("nothing to do");

        timeout(LIMIT, set_up_later(&state, SCHEDULE, set_up))
            .await
            .unwrap();

        assert_eq!(state.bash_health.is_ready(), ready);
    }
}
