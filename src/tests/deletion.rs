//! What `/v1/delete` reports and what it leaves behind.
use super::{file_management::is_empty, *};
use rustix::fs::{CWD, RenameFlags, renameat_with};
use std::{
    os::unix::fs::PermissionsExt as _,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

fn delete(path: &str) -> Request<Body> {
    request_in_ns("/v1/delete", json!({"path": path, "recursive": true}))
}

/// Also when a command renames the directory above it at the same time.
#[tokio::test]
async fn bytes_freed_is_the_size_of_the_directory_that_was_deleted() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let parents = ["a", "b"].map(|name| workspace.join(name));
    for _ in 0..200 {
        for (parent, size) in parents.iter().zip([1, 1000]) {
            std::fs::create_dir_all(parent.join("dir")).unwrap();
            std::fs::write(parent.join("dir/file"), vec![0; size]).unwrap();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let command = std::thread::spawn({
            let (stop, [a, b]) = (Arc::clone(&stop), parents.clone());
            move || {
                while !stop.load(Ordering::Relaxed) {
                    renameat_with(CWD, &a, CWD, &b, RenameFlags::EXCHANGE).unwrap();
                }
            }
        });
        let response = app.clone().oneshot(delete("a/dir")).await.unwrap();
        stop.store(true, Ordering::Relaxed);
        command.join().unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let left = parents
            .iter()
            .find_map(|parent| std::fs::metadata(parent.join("dir/file")).ok())
            .unwrap();
        assert_eq!(error_body(response).await["bytes_freed"], 1001 - left.len());
    }
}

/// Also when the client closes the connection before it gets the response.
#[tokio::test]
async fn deleted_directory_leaves_the_disk() {
    let state = test_state();
    let key = crate::identity::namespace_storage_key("ns");
    let directory = test_workspace(&state, "ns").join("dir");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("file"), "text").unwrap();
    // Goes on until the request was closed after it had started to delete.
    while directory.exists() {
        let (locked, is_locked) = tokio::sync::oneshot::channel();
        let (release, is_released) = mpsc::channel::<()>();
        let other_change = std::thread::spawn({
            let (budget, key) = (state.workspace_budget.clone(), key.clone());
            move || {
                budget.change_files(&key, &[], || {
                    locked.send(()).unwrap();
                    let _ = is_released.recv();
                    Ok(0)
                })
            }
        });
        is_locked.await.unwrap();
        let response = app(state.clone()).oneshot(delete("dir"));
        assert!(timeout(Duration::from_millis(50), response).await.is_err());
        drop(release);
        other_change.join().unwrap().unwrap();
        wait_until("the request ends", || {
            state.namespace_gate.try_acquire_reset(&key).is_some()
        })
        .await;
    }
    wait_until("the trash is emptied", || {
        is_empty(&state.workspace_root.join(".runtime-trash"))
    })
    .await;
}

/// On a full file system, a deletion could not create it.
#[tokio::test]
async fn trash_exists_from_the_start() {
    let state = test_state();
    let lock = crate::workspace_sweep::sweep(&state.workspace_budget).await;
    assert!(lock.is_some());
    let trash = std::fs::metadata(state.workspace_root.join(".runtime-trash")).unwrap();
    assert_eq!(trash.permissions().mode() & 0o777, 0o700);
}

/// The size of a workspace leaves out what is more than 128 levels below it.
#[tokio::test]
async fn files_that_are_too_deep_to_be_counted_do_not_make_the_usage_wrong() {
    let state = test_state();
    let budget = state.workspace_budget.clone();
    let key = crate::identity::namespace_storage_key("ns");
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    for (levels, is_counted) in [(127, true), (128, false), (200, false)] {
        let path = format!("top/{}file", "d/".repeat(levels));
        let file = workspace.join(&path);
        let write = request_in_ns("/v1/write", json!({"path": path, "content": "new"}));
        for (request, size) in [(write, 3), (delete(&path), 0), (delete("top"), 0)] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, vec![0; 5000]).unwrap();
            std::fs::write(workspace.join("other"), vec![0; 4000]).unwrap();
            drop(budget.command_started(&key));
            let usage = |size| 4000 + if is_counted { size } else { 0 };
            assert_eq!(budget.namespace_bytes(&key), usage(5000), "{levels}");

            let uri = request.uri().clone();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let is_exact = budget.namespace_bytes(&key) == usage(size);
            assert!(is_exact, "{levels} {uri} {}", budget.namespace_bytes(&key));
        }
    }
}
