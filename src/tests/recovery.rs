use super::*;
use crate::self_check::{RecoverySchedule, check_at_startup, maintain};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);
const SHORT: Duration = Duration::from_millis(300);

fn schedule(max_attempts: u32) -> RecoverySchedule {
    RecoverySchedule {
        first_delay: Duration::from_millis(5),
        max_delay: Duration::from_millis(20),
        max_attempts,
    }
}

/// Makes the self-check fail like a sandbox that does not work.
fn break_sandbox(state: &mut AppState) {
    state.bash_sandbox.effective = BashSandboxMode::Unavailable;
}

#[tokio::test]
async fn bash_recovers_when_the_self_check_passes() {
    let state = test_state();
    check_at_startup(&state).await;
    assert!(state.bash_health.is_ready());
    let maintenance = tokio::spawn(maintain(state.clone(), schedule(3)));

    state.bash_health.latch_enforcement_failure("test");
    wait_until("bash is available again", || state.bash_health.is_ready()).await;

    assert!(state.bash_health.failure().is_none());
    let output = run_command(&state, "echo works").await;
    assert_eq!(output.stdout, "works\n");
    assert!(!maintenance.is_finished());
    maintenance.abort();
    // The checks leave nothing in the workspace, and they are no operations of a client.
    let jails = state.workspace_root.join(".runtime-jails");
    let left = std::fs::read_dir(jails).unwrap().count();
    assert_eq!(left, 0);
    assert!(!state.trace_sink.path().exists());
}

#[tokio::test]
async fn capabilities_are_complete_after_bash_has_worked_once() {
    let mut state = test_state();
    state.max_output_chars = 1;
    let supervisor = CommandSupervisor::test_direct().with_max_concurrent(3, SHORT);
    state.command_supervisor = Some(supervisor);
    let mut broken = state.clone();
    break_sandbox(&mut broken);
    let app = app(state.clone());

    check_at_startup(&broken).await;
    let (_, before) = get(&app, "/v1/capabilities").await;
    assert_eq!(before, json!(null));

    check_at_startup(&state).await;
    let (_, after) = get(&app, "/v1/capabilities").await;
    assert_eq!(after["commands"]["max_concurrent"], 3);
    let programs = after["programs"].as_array().unwrap();
    assert!(programs.contains(&json!("bash")), "{after}");
}

#[tokio::test]
async fn persistent_failure_ends_the_maintenance_with_the_first_reason() {
    let mut state = test_state();
    break_sandbox(&mut state);
    let health = state.bash_health.clone();
    let maintenance = maintain(state, schedule(3));
    let watch = async {
        health.latch_enforcement_failure("the first problem");
        std::future::pending::<String>().await
    };

    let reason = timeout(LIMIT, async {
        tokio::select! { reason = maintenance => reason, reason = watch => reason }
    })
    .await
    .expect("the maintenance must give up");

    assert!(reason.contains("the first problem"), "{reason}");
    assert!(!health.is_ready());
}

#[tokio::test]
async fn failing_again_right_after_every_recovery_ends_the_maintenance() {
    let state = test_state();
    let health = state.bash_health.clone();
    let failing = tokio::spawn(async move {
        loop {
            health.latch_enforcement_failure("again");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });

    timeout(LIMIT, maintain(state, schedule(3)))
        .await
        .expect("the maintenance must give up");

    failing.abort();
}

#[tokio::test]
async fn failed_check_at_startup_is_retried_without_an_end() {
    let mut state = test_state();
    break_sandbox(&mut state);
    check_at_startup(&state).await;

    assert_eq!(state.bash_health.failure().unwrap().0, "self_check");
    let reason = state.bash_health.reason();
    assert!(reason.contains("sandbox unavailable"), "{reason}");
    assert!(
        timeout(SHORT, maintain(state, schedule(3))).await.is_err(),
        "a restart would not help"
    );
}

#[tokio::test]
async fn bash_does_not_recover_during_shutdown() {
    let state = test_state();
    state.bash_health.latch_enforcement_failure("test");
    state.command_supervisor.as_ref().unwrap().shutdown().await;

    let _ = timeout(SHORT, maintain(state.clone(), schedule(0))).await;

    assert!(!state.bash_health.is_ready());
}
