use super::*;
use crate::runtime_fetch_proxy::{CommandBindingPhase, OutputCommitGuard};
use std::sync::{Arc, Mutex};

async fn write(app: &Router, namespace: &str, path: &str, bytes: usize) -> StatusCode {
    let body = json!({"namespace": namespace, "path": path, "content": "x".repeat(bytes)});
    call(app, "/v1/write", body).await.0
}

async fn bash(app: &Router, namespace: &str, command: &str) {
    let body = json!({"namespace": namespace, "command": command});
    let (status, body) = call(app, "/v1/bash", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["exit_code"], 0, "{body}");
}

pub(super) fn size_on_disk(root: &Path) -> u64 {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".runtime-meta")
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.metadata().unwrap().len())
        .sum()
}

#[tokio::test]
async fn namespace_over_its_limit_does_not_take_space_from_others() {
    let mut state = test_state();
    state.workspace_budget =
        WorkspaceBudget::with_namespace_limit(&state.workspace_root, 1000, 400).unwrap();
    let app = app(state);
    assert_eq!(write(&app, "a", "small", 10).await, StatusCode::OK);
    bash(
        &app,
        "a",
        "truncate -s 5000 sparse; head -c 5000 /dev/zero > real",
    )
    .await;

    let request = json!({"namespace": "a", "path": "new", "content": "x"});
    let (status, body) = call(&app, "/v1/write", request).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "quota_exceeded");
    assert!(body["error"].as_str().unwrap().contains("this namespace"));
    // Writes that need no more space still work.
    assert_eq!(write(&app, "a", "small", 10).await, StatusCode::OK);
    assert_eq!(write(&app, "a", "small", 3).await, StatusCode::OK);

    assert_eq!(write(&app, "b", "file", 401).await, StatusCode::CONFLICT);
    assert_eq!(write(&app, "b", "file", 400).await, StatusCode::OK);
    // `a` counts as 400, so 200 are left.
    assert_eq!(write(&app, "c", "file", 201).await, StatusCode::CONFLICT);
    assert_eq!(write(&app, "c", "file", 200).await, StatusCode::OK);

    bash(&app, "a", "rm sparse real").await;
    assert_eq!(write(&app, "a", "new", 397).await, StatusCode::OK);
}

#[tokio::test]
async fn files_are_measured_again_only_after_a_command() {
    let state = test_state();
    let budget = state.workspace_budget.clone();
    let host_path = test_workspace(&state, "ns").join("host");
    let app = app(state);
    assert_eq!(write(&app, "other", "file", 1000).await, StatusCode::OK);
    bash(&app, "ns", "head -c 100 /dev/zero > generated").await;
    assert_eq!(write(&app, "ns", "file", 10).await, StatusCode::OK);
    assert_eq!(budget.used_bytes(), 1110);

    // A file that the runtime cannot know about shows whether it looks at the directory.
    std::fs::write(&host_path, [0; 10_000]).unwrap();
    assert_eq!(write(&app, "ns", "file", 20).await, StatusCode::OK);
    assert_eq!(write(&app, "other", "file", 1).await, StatusCode::OK);
    assert_eq!(budget.used_bytes(), 121);

    bash(&app, "ns", "rm generated").await;
    wait_until("the end of the command triggers a measurement", || {
        budget.used_bytes() == 10_021
    })
    .await;
}

#[tokio::test]
async fn reset_right_after_a_command_frees_the_space() {
    let state = test_state();
    let budget = state.workspace_budget.clone();
    let app = app(state);
    for _ in 0..20 {
        bash(&app, "ns", "head -c 1000 /dev/zero > file").await;
        let (status, body) = call(&app, "/v1/reset", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(budget.used_bytes(), 0);
    }
    // The measurement that the last command has started does not find its file any more.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(budget.used_bytes(), 0);
}

#[tokio::test]
async fn canceled_command_does_not_leave_the_namespace_unmeasured() {
    let state = test_state();
    let budget = state.workspace_budget.clone();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let command = "head -c 100 /dev/zero > generated; touch started; sleep 30";
    let request = request_in_ns("/v1/bash", json!({"command": command}));
    let request = tokio::spawn(app.clone().oneshot(request));
    wait_until("the command starts", || workspace.join("started").exists()).await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    wait_until("the canceled command is counted", || {
        budget.used_bytes() == 100
    })
    .await;
    assert_eq!(write(&app, "ns", "file", 10).await, StatusCode::OK);

    std::fs::write(workspace.join("host"), [0; 10_000]).unwrap();
    assert_eq!(write(&app, "ns", "file", 20).await, StatusCode::OK);
    assert_eq!(budget.used_bytes(), 120);
}

#[tokio::test]
async fn stalled_upload_does_not_hide_changes_of_other_namespaces() {
    let mut state = test_state();
    state.workspace_budget = WorkspaceBudget::new(&state.workspace_root, 1000).unwrap();
    let budget = state.workspace_budget.clone();
    let app = app(state);
    assert_eq!(write(&app, "b", "file", 800).await, StatusCode::OK);
    let (upload, finish) = stalled_upload(&app, "a", "file", 100).await;

    assert_eq!(write(&app, "c", "file", 500).await, StatusCode::CONFLICT);
    let (status, _) = call(&app, "/v1/reset", json!({"namespace": "b"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(budget.used_bytes(), 0);
    assert_eq!(write(&app, "c", "file", 500).await, StatusCode::OK);

    bash(&app, "b", "head -c 700 /dev/zero > file").await;
    wait_until("the files of the command are counted", || {
        budget.used_bytes() == 1200
    })
    .await;
    assert_eq!(write(&app, "d", "file", 1).await, StatusCode::CONFLICT);

    drop(finish);
    assert_eq!(upload.await.unwrap(), StatusCode::OK);
    assert_eq!(budget.used_bytes(), 1300);
}

#[tokio::test]
async fn unfinished_upload_is_counted_once_and_its_target_at_the_end() {
    let state = test_state();
    let budget = state.workspace_budget.clone();
    let root = state.workspace_root.clone();
    let app = app(state);
    assert_eq!(write(&app, "ns", "target", 10).await, StatusCode::OK);
    let (upload, finish) = stalled_upload(&app, "ns", "target", 300).await;
    assert!(size_on_disk(&root) >= 310);

    // The command changes the file that the upload will replace.
    bash(&app, "ns", "head -c 50 /dev/zero > target").await;
    wait_until("the temporary file is not counted", || {
        budget.used_bytes() == 50
    })
    .await;
    drop(finish);
    assert_eq!(upload.await.unwrap(), StatusCode::OK);
    assert_eq!(budget.used_bytes(), 300);
    assert_eq!(size_on_disk(&root), 300);

    let restarted = WorkspaceBudget::new(&root, 1000).unwrap();
    restarted.measure();
    assert_eq!(restarted.used_bytes(), 300);
}

#[tokio::test]
async fn usage_is_exact_after_a_command_has_moved_the_directory_of_an_upload() {
    // `is_replaced`: the command puts a file of the same length in the old place.
    for (old_bytes, new_bytes, is_replaced, is_completed) in [
        (0, 300, false, true),
        (50, 300, false, true),
        (50, 0, false, true),
        (50, 300, false, false),
        (0, 300, true, true),
        (50, 300, true, true),
        (50, 0, true, true),
    ] {
        let state = test_state();
        let budget = state.workspace_budget.clone();
        let gate = state.namespace_gate.clone();
        let workspace = test_workspace(&state, "ns");
        let key = crate::identity::namespace_storage_key("ns");
        let app = app(state);
        assert_eq!(write(&app, "ns", "project/other", 7).await, StatusCode::OK);
        if old_bytes > 0 {
            assert_eq!(
                write(&app, "ns", "project/data", old_bytes).await,
                StatusCode::OK
            );
        }
        let command = tokio::spawn({
            let app = app.clone();
            async move {
                let mut command =
                    "touch started; until test -e go; do sleep 0.01; done; mv project moved"
                        .to_string();
                if is_replaced {
                    command += "; mkdir project; ";
                    command += &format!("head -c {new_bytes} /dev/zero > project/data");
                }
                bash(&app, "ns", &command).await;
            }
        });
        wait_until("the command starts", || workspace.join("started").exists()).await;
        let (upload, finish) = stalled_upload(&app, "ns", "project/data", new_bytes).await;
        std::fs::write(workspace.join("go"), "").unwrap();
        command.await.unwrap();
        let others = 7 + if is_replaced { new_bytes } else { 0 };
        let before = (others + old_bytes) as u64;
        assert_eq!(budget.namespace_bytes(&key), before);

        if is_completed {
            drop(finish);
            assert_eq!(upload.await.unwrap(), StatusCode::OK);
        } else {
            upload.abort();
        }
        wait_until("the upload has ended", || {
            gate.try_acquire_reset(&key).is_some()
        })
        .await;
        let expected = (others + if is_completed { new_bytes } else { old_bytes }) as u64;
        assert_eq!(size_on_disk(&workspace), expected);
        assert_eq!(
            budget.namespace_bytes(&key),
            expected,
            "{old_bytes} {new_bytes} {is_replaced}"
        );
    }
}

/// Reports what a small disk would report.
fn disk_with(bytes: u64) -> impl Fn(&Path) -> std::io::Result<u64> + Send + Sync {
    move |root| Ok(bytes.saturating_sub(size_on_disk(root)))
}

fn chunked(bytes: usize) -> Body {
    let chunks = (0..bytes / 1000).map(|_| Ok::<_, std::io::Error>("x".repeat(1000)));
    Body::from_stream(futures_util::stream::iter(chunks.collect::<Vec<_>>()))
}

#[tokio::test]
async fn upload_can_use_the_free_space_of_the_disk() {
    for (free, sizes, expected) in [
        (300_000, vec![200_000], StatusCode::OK),
        (200_000, vec![90_000, 90_000], StatusCode::OK),
        (100_000, vec![200_000], StatusCode::INSUFFICIENT_STORAGE),
    ] {
        let mut state = test_state();
        state.workspace_budget = WorkspaceBudget::with_capacity_probe(
            &state.workspace_root,
            10_000_000,
            Arc::new(disk_with(free)),
        )
        .unwrap();
        let root = state.workspace_root.clone();
        let app = app(state);
        // One after the other: `disk_with` must not walk while files are renamed.
        for (index, size) in sizes.iter().enumerate() {
            let request = upload("ns", &format!("file{index}"), chunked(*size));
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{free} {sizes:?}");
        }
        let kept = if expected == StatusCode::OK {
            sizes.iter().sum::<usize>()
        } else {
            0
        };
        assert_eq!(size_on_disk(&root), kept as u64, "{free} {sizes:?}");
    }
}

#[tokio::test]
async fn uploads_at_the_same_time_can_use_the_free_space_of_the_disk() {
    let mut state = test_state();
    state.workspace_budget = WorkspaceBudget::with_capacity_probe(
        &state.workspace_root,
        10_000_000,
        Arc::new(disk_with(200_000)),
    )
    .unwrap();
    let root = state.workspace_root.clone();
    let app = app(state);
    let (first, finish) = stalled_upload(&app, "ns", "first", 90_000).await;
    let second = app.clone().oneshot(upload("ns", "second", chunked(90_000)));
    assert_eq!(second.await.unwrap().status(), StatusCode::OK);
    let third = app.clone().oneshot(upload("ns", "third", chunked(90_000)));
    assert_eq!(
        third.await.unwrap().status(),
        StatusCode::INSUFFICIENT_STORAGE
    );
    drop(finish);
    assert_eq!(first.await.unwrap(), StatusCode::OK);
    assert_eq!(size_on_disk(&root), 180_000);
}

#[test]
fn fetch_output_can_use_the_free_space_of_the_disk() {
    let root = tempdir().unwrap();
    let budget =
        WorkspaceBudget::with_capacity_probe(root.path(), 10_000, Arc::new(disk_with(300)))
            .unwrap();
    let phase = Arc::new(Mutex::new(CommandBindingPhase::Active));
    let mut output =
        OutputCommitGuard::new(root.path(), "ns", "/workspace/file", &budget, phase).unwrap();
    for _ in 0..20 {
        output.write_chunk(&[0; 10]).unwrap();
    }
    output.commit_if_active().unwrap();
    assert_eq!(budget.used_bytes(), 200);
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_directory_does_not_prevent_writes() {
    use std::os::unix::fs::PermissionsExt as _;

    let state = test_state();
    let locked = test_workspace(&state, "ns").join("locked");
    let app = app(state);
    bash(&app, "ns", "mkdir -m 000 locked").await;
    assert_eq!(write(&app, "ns", "file", 10).await, StatusCode::OK);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn usage_matches_the_files_after_concurrent_writes_and_measurements() {
    let root = tempdir().unwrap();
    let budget = WorkspaceBudget::new(root.path(), 1_000_000).unwrap();
    std::fs::create_dir(root.path().join("ns")).unwrap();
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let (budget, root) = (&budget, root.path());
            scope.spawn(move || {
                for round in 0..200_u64 {
                    let path = root.join("ns").join(format!("{writer}-{}", round % 5));
                    let len = round * 7 % 100;
                    let mut reservation = budget.reserve_replace(&path, len).unwrap();
                    let temporary = path.with_file_name(reservation.temporary_name());
                    std::fs::write(&temporary, vec![0; len as usize]).unwrap();
                    reservation.written(len);
                    if round % 3 == 0 {
                        std::fs::remove_file(temporary).unwrap();
                    } else {
                        reservation
                            .commit(|| std::fs::rename(&temporary, &path))
                            .unwrap();
                    }
                }
            });
        }
        scope.spawn(|| {
            for _ in 0..200 {
                drop(budget.command_started("ns"));
                budget.recount("ns");
            }
        });
    });
    // Nothing is left to measure, so this is the sum of all updates.
    drop(budget.reserve_replace("ns/last", 0).unwrap());
    assert_eq!(budget.used_bytes(), size_on_disk(root.path()));
}
