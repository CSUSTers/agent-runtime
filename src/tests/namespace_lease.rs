use super::*;
use crate::identity::namespace_storage_key;

async fn reset(app: &Router, namespace: &str) -> StatusCode {
    let body = json!({"namespace": namespace});
    call(app, "/v1/reset", body).await.0
}

#[tokio::test]
async fn every_namespace_endpoint_waits_for_a_running_reset() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    fs::create_dir_all(&workspace).await.unwrap();
    for name in ["source.txt", "moved"] {
        fs::write(workspace.join(name), b"before\n").await.unwrap();
    }
    let reset_lease = state
        .namespace_gate
        .try_acquire_reset(&namespace_storage_key("ns"))
        .unwrap();
    let app = app(state);
    let requests = [
        request_in_ns("/v1/read", json!({"path": "source.txt"})),
        request_in_ns("/v1/read_bytes", json!({"path": "source.txt"})),
        request_in_ns("/v1/grep", json!({"pattern": "before"})),
        request_in_ns("/v1/write", json!({"path": "new.txt", "content": "text"})),
        request_in_ns("/v1/list", json!({})),
        request_in_ns("/v1/stat", json!({"path": "source.txt"})),
        request_in_ns("/v1/delete", json!({"path": "missing"})),
        request_in_ns("/v1/move", json!({"from": "moved", "to": "moved.txt"})),
        request_in_ns(
            "/v1/edit",
            json!({"path": "source.txt", "patch": "@@ -1 +1 @@\n-before\n+after\n"}),
        ),
        request_in_ns("/v1/bash", json!({"command": "echo done"})),
        request_in_ns("/v1/exec", json!({"command": "echo done"})),
        upload("ns", "upload.bin", Body::from("bytes")),
    ];
    let mut responses = requests.map(|request| {
        let path = request.uri().path().to_string();
        (path, tokio::spawn(app.clone().oneshot(request)))
    });

    tokio::time::sleep(Duration::from_millis(100)).await;
    for (path, response) in &responses {
        assert!(!response.is_finished(), "{path} ignored the namespace lock");
    }

    drop(reset_lease);
    for (path, response) in &mut responses {
        let response = response.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
    }
}

#[tokio::test]
async fn canceled_write_keeps_the_workspace_until_its_worker_exits() {
    for (path, mut body) in [
        ("/v1/write", json!({"content": "written\n"})),
        (
            "/v1/edit",
            json!({"patch": "@@ -1 +1 @@\n-before\n+after and longer\n"}),
        ),
    ] {
        let mut state = test_state();
        let (reached, mut worker_reached) = tokio::sync::mpsc::unbounded_channel();
        let (finish, may_finish) = std::sync::mpsc::channel::<()>();
        let may_finish = std::sync::Mutex::new(may_finish);
        // The capacity probe runs in the worker that reserves quota for the write.
        state.workspace_budget = WorkspaceBudget::with_capacity_probe(
            &state.workspace_root,
            1024,
            std::sync::Arc::new(move |_: &Path| {
                reached.send(()).unwrap();
                may_finish.lock().unwrap().recv().unwrap();
                Ok(u64::MAX)
            }),
        )
        .unwrap();
        let workspace = test_workspace(&state, "ns");
        fs::create_dir_all(&workspace).await.unwrap();
        fs::write(workspace.join("note.txt"), b"before\n")
            .await
            .unwrap();
        let app = app(state);
        body["path"] = json!("note.txt");
        let request = tokio::spawn(app.clone().oneshot(request_in_ns(path, body)));

        worker_reached.recv().await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert_eq!(reset(&app, "ns").await, StatusCode::CONFLICT, "{path}");
        assert!(workspace.join("note.txt").is_file(), "{path}");

        finish.send(()).unwrap();
        timeout(Duration::from_secs(5), async {
            while reset(&app, "ns").await != StatusCode::OK {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(!workspace.exists(), "{path}");
    }
}

#[tokio::test]
async fn stalled_upload_blocks_the_reset_of_its_own_namespace_only() {
    let state = test_state();
    let other = test_workspace(&state, "other");
    fs::create_dir_all(&other).await.unwrap();
    let app = app(state);
    let (upload, finish) = stalled_upload(&app, "ns", "upload.bin", 10).await;

    assert_eq!(reset(&app, "ns").await, StatusCode::CONFLICT);
    assert_eq!(reset(&app, "other").await, StatusCode::OK);
    assert!(!other.exists());

    drop(finish);
    assert_eq!(upload.await.unwrap(), StatusCode::OK);
    assert_eq!(reset(&app, "ns").await, StatusCode::OK);
}

#[tokio::test]
async fn download_blocks_the_reset_until_its_response_is_gone() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    fs::create_dir_all(&workspace).await.unwrap();
    fs::write(workspace.join("file"), "text").await.unwrap();
    let app = app(state);
    let request = request_in_ns("/v1/read_bytes", json!({"path": "file"}));
    let download = app.clone().oneshot(request).await.unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(reset(&app, "ns").await, StatusCode::CONFLICT);
    drop(download);
    assert_eq!(reset(&app, "ns").await, StatusCode::OK);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn namespace_of_a_canceled_command_is_free_only_after_its_process_is_gone() {
    let state = test_state();
    let gate = state.namespace_gate.clone();
    let key = namespace_storage_key("ns");
    let pid_file = test_workspace(&state, "ns").join("pid");
    let app = app(state);
    let command = "echo $$ > pid.tmp; mv pid.tmp pid; exec sleep 30";
    let request = request_in_ns("/v1/bash", json!({"command": command}));
    let request = tokio::spawn(app.clone().oneshot(request));
    wait_until("the command starts", || pid_file.exists()).await;
    let pid = fs::read_to_string(&pid_file).await.unwrap();
    let process = Path::new("/proc").join(pid.trim());
    assert!(process.exists());
    assert_eq!(reset(&app, "ns").await, StatusCode::CONFLICT);

    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    timeout(Duration::from_secs(5), async {
        // No sleep between the attempts: the lock must not be free while the process lives.
        while gate.try_acquire_reset(&key).is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!process.exists());
}
