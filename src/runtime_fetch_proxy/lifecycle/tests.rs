use super::*;

#[tokio::test(start_paused = true)]
async fn waiting_works_again_after_a_timeout() {
    let proxy = CommandLifecycleLease::default();
    let command = proxy.for_command();
    let stuck = (command.stuck_task(), proxy.stuck_task());
    assert_eq!(command.revoke_and_wait().await, Err(DrainTimeout));
    assert_eq!(proxy.revoke_and_wait().await, Err(DrainTimeout));
    drop(stuck);
    command.revoke_and_wait().await.unwrap();
    proxy.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn a_panic_in_a_task_affects_no_other_task() {
    let proxy = CommandLifecycleLease::default();
    let [panicked, other] = [proxy.for_command(), proxy.for_command()];
    let (finish, finished) = tokio::sync::oneshot::channel();
    panicked.spawn(async { panic!("this panic is part of the test") });
    other.spawn(async {
        finish.send(()).unwrap();
    });
    // The tasks run in this order.
    finished.await.unwrap();
    panicked.revoke_and_wait().await.unwrap();
    proxy.revoke_and_wait().await.unwrap();
}

#[tokio::test]
async fn revoked_tasks_do_not_start() {
    let proxy = CommandLifecycleLease::default();
    let command = proxy.for_command();
    command.spawn(async { panic!("the command has ended") });
    proxy.request_revoke();
    command.revoke_and_wait().await.unwrap();
    assert_eq!(command.commit(|| ()), None);
}
