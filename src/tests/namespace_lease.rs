use super::*;
use crate::identity::namespace_storage_key;

async fn reset(app: &Router, namespace: &str) -> StatusCode {
    app.clone()
        .oneshot(request_with_json(
            "/v1/reset",
            json!({"namespace": namespace, "run_id": "reset"}),
        ))
        .await
        .unwrap()
        .status()
}

fn write_bytes_request(namespace: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/write_bytes")
        .header("x-runtime-namespace", namespace)
        .header("x-runtime-run-id", "run")
        .header("x-runtime-path", "/workspace/upload.bin")
        .body(body)
        .unwrap()
}

#[tokio::test]
async fn every_namespace_endpoint_waits_for_a_running_reset() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    fs::create_dir_all(&workspace).await.unwrap();
    fs::write(workspace.join("source.txt"), b"before\n")
        .await
        .unwrap();
    let reset_lease = state
        .namespace_gate
        .try_acquire_reset(&namespace_storage_key("ns"))
        .unwrap();
    let app = app(state);
    let json_request = |path: &str, extra: serde_json::Value| {
        let mut body = json!({"namespace": "ns", "run_id": "run"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        request_with_json(path, body)
    };
    let requests = [
        json_request("/v1/read", json!({"path": "source.txt"})),
        json_request("/v1/read_bytes", json!({"path": "source.txt"})),
        json_request("/v1/grep", json!({"pattern": "before"})),
        json_request("/v1/write", json!({"path": "new.txt", "content": "text"})),
        json_request(
            "/v1/edit",
            json!({"path": "source.txt", "patch": "@@ -1 +1 @@\n-before\n+after\n"}),
        ),
        json_request("/v1/bash", json!({"command": "echo done"})),
        write_bytes_request("ns", Body::from("bytes")),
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
    for (path, extra) in [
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
        let mut body = json!({"namespace": "ns", "run_id": "run", "path": "note.txt"});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let request = tokio::spawn(app.clone().oneshot(request_with_json(path, body)));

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
    let (reached, body_reached) = tokio::sync::oneshot::channel();
    let (finish, may_finish) = tokio::sync::oneshot::channel::<()>();
    let body = Body::from_stream(futures_util::stream::once(async move {
        reached.send(()).unwrap();
        may_finish.await.unwrap();
        Ok::<_, std::convert::Infallible>("bytes")
    }));
    let upload = tokio::spawn(app.clone().oneshot(write_bytes_request("ns", body)));

    body_reached.await.unwrap();
    assert_eq!(reset(&app, "ns").await, StatusCode::CONFLICT);
    assert_eq!(reset(&app, "other").await, StatusCode::OK);
    assert!(!other.exists());

    finish.send(()).unwrap();
    assert_eq!(upload.await.unwrap().unwrap().status(), StatusCode::OK);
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
    let request = tokio::spawn(app.clone().oneshot(request_with_json(
        "/v1/bash",
        json!({
            "namespace": "ns",
            "run_id": "run",
            "command": "echo $$ > pid.tmp; mv pid.tmp pid; exec sleep 30",
        }),
    )));
    timeout(Duration::from_secs(5), async {
        while !pid_file.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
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
