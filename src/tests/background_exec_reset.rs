//! /v1/reset while background commands run.
use super::*;

#[tokio::test]
async fn running_exec_prevents_a_reset_and_is_named() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let command = json!({"command": "echo $$ > pid; sleep 1000"});
    let (_, exec) = call(&app, "/v1/exec", command).await;

    let (status, body) = call(&app, "/v1/reset", json!({})).await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "namespace_active");
    assert_eq!(body["exec_ids"], json!([exec["exec_id"]]));
    assert!(workspace.exists());

    call(&app, "/v1/exec/stop", json!({"exec_id": exec["exec_id"]})).await;
    let (status, _) = call(&app, "/v1/reset", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    // Nothing of the old namespace is left.
    let (_, list) = call(&app, "/v1/exec/list", json!({})).await;
    assert_eq!(list["execs"], json!([]));
}

#[tokio::test]
async fn reset_can_stop_the_execs_before_requests_that_came_later() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    for _ in 0..2 {
        let command = json!({"command": "touch old; sleep 1000"});
        let (status, _) = call(&app, "/v1/exec", command).await;
        assert_eq!(status, StatusCode::OK);
    }
    wait_until("a command starts", || workspace.join("old").exists()).await;

    let reset = call(&app, "/v1/reset", json!({"stop_execs": true}));
    // The reset is polled first, so it is in the queue when these arrive.
    let create = call(&app, "/v1/exec", json!({"command": "ls; echo new > new"}));
    let (reset, (status, exec)) = tokio::join!(biased; reset, create);

    assert_eq!(reset.0, StatusCode::OK, "{}", reset.1);
    assert_eq!(reset.1["removed"], true);
    assert_eq!(status, StatusCode::OK, "{exec}");
    let mut output = json!({"next_cursor": "0"});
    while output["state"] != "exited" {
        let body = json!({"exec_id": exec["exec_id"], "wait_ms": 10_000});
        output = call(&app, "/v1/exec/output", body).await.1;
    }
    assert_eq!(output["termination"], "exited");
    assert_eq!(output["chunks"], json!([]));
    assert!(workspace.join("new").exists());
    assert!(!workspace.join("old").exists());
}

#[tokio::test]
async fn reset_does_not_wait_for_an_exec_in_the_queue() {
    let mut state = test_state();
    let limit = Duration::from_secs(20);
    let supervisor = CommandSupervisor::test_direct().with_max_concurrent(0, limit);
    state.bash_health = supervisor.health();
    state.command_supervisor = Some(supervisor);
    let app = app(state);

    let create = call(&app, "/v1/exec", json!({"command": "true"}));
    let reset = call(&app, "/v1/reset", json!({"stop_execs": true}));
    let both = async { tokio::join!(biased; create, reset) };
    let (create, reset) = timeout(Duration::from_secs(10), both).await.unwrap();

    assert_eq!(reset.0, StatusCode::OK, "{}", reset.1);
    assert_eq!(create.0, StatusCode::CONFLICT, "{}", create.1);
    assert_eq!(create.1["code"], "reset_in_progress");
}

#[tokio::test]
async fn reset_does_not_hide_that_an_exec_may_have_run() {
    let mut state = test_state();
    let supervisor = CommandSupervisor::test_direct_with_late_start(Duration::ZERO);
    state.bash_health = supervisor.health();
    state.command_supervisor = Some(supervisor);
    let started = test_workspace(&state, "ns").join("started");
    let app = app(state);

    let create = call(
        &app,
        "/v1/exec",
        json!({"command": "touch started; sleep 1000"}),
    );
    let reset = async {
        wait_until("the command starts", || started.exists()).await;
        call(&app, "/v1/reset", json!({"stop_execs": true})).await
    };
    let (create, reset) = tokio::join!(create, reset);

    assert_eq!(create.1["code"], "internal", "{}", create.1);
    assert_eq!(create.1["retryable"], false);
    assert_eq!(reset.0, StatusCode::OK, "{}", reset.1);
}

#[tokio::test]
async fn exec_in_the_queue_prevents_a_reset_but_is_not_named() {
    let mut state = test_state();
    let limit = Duration::from_secs(20);
    let supervisor = CommandSupervisor::test_direct().with_max_concurrent(1, limit);
    let slot = supervisor.command_slot("other").await.unwrap();
    state.bash_health = supervisor.health();
    state.command_supervisor = Some(supervisor);
    let execs = state.execs.clone();
    let app = app(state);

    let create = call(&app, "/v1/exec", json!({"command": "true"}));
    let reset = async {
        wait_until("the exec is in the queue", || execs.count().0 > 0).await;
        let answer = call(&app, "/v1/reset", json!({})).await;
        drop(slot);
        answer
    };
    let (create, reset) = tokio::join!(create, reset);

    assert_eq!(reset.0, StatusCode::CONFLICT);
    assert_eq!(reset.1["code"], "namespace_active");
    // No endpoint knows the id before the command runs.
    assert!(reset.1.get("exec_ids").is_none(), "{}", reset.1);
    assert_eq!(create.0, StatusCode::OK, "{}", create.1);
}

#[tokio::test]
async fn repeated_reset_does_not_delete_what_was_written_after_the_first() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let (upload, finish) = stalled_upload(&app, "ns", "upload.bin", 10).await;

    let reset = || call(&app, "/v1/reset", json!({"stop_execs": true}));
    let write = json!({"path": "new.txt", "content": "text"});
    let write = call(&app, "/v1/write", write);
    // They are polled in this order, so all three arrive before the upload ends.
    let end_upload = async { drop(finish) };
    let (first, write, repeated, ()) = tokio::join!(biased; reset(), write, reset(), end_upload);

    assert_eq!(repeated.0, StatusCode::CONFLICT);
    assert_eq!(repeated.1["code"], "reset_in_progress");
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(write.0, StatusCode::OK, "{}", write.1);
    assert_eq!(upload.await.unwrap(), StatusCode::OK);
    assert!(!workspace.join("upload.bin").exists());
    assert_eq!(std::fs::read(workspace.join("new.txt")).unwrap(), b"text");
    assert_eq!(reset().await.0, StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn stalled_upload_ends_the_wait_of_a_reset() {
    let state = test_state();
    let app = app(state);
    let (upload, finish) = stalled_upload(&app, "ns", "upload.bin", 10).await;

    let reset = call(&app, "/v1/reset", json!({"stop_execs": true}));
    let write = call(
        &app,
        "/v1/write",
        json!({"path": "a.txt", "content": "text"}),
    );
    let ((status, body), write) = tokio::join!(biased; reset, write);

    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "namespace_active");
    assert!(body.get("exec_ids").is_none());
    assert_eq!(write.0, StatusCode::OK);
    drop(finish);
    assert_eq!(upload.await.unwrap(), StatusCode::OK);
}
