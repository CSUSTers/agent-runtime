use super::*;

async fn reset(app: &Router) -> ResetResponse {
    let (status, body) = call(app, "/v1/reset", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_value(body).unwrap()
}

#[tokio::test]
async fn reset_of_a_namespace_without_files_removes_nothing() {
    let app = app(test_state());
    assert!(!reset(&app).await.removed);
}

#[cfg(unix)]
#[tokio::test]
async fn reset_removes_a_symbolic_link_but_not_its_target() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let jails = state.workspace_root.join(".runtime-jails");
    let jail = jails.join(workspace.file_name().unwrap());
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("keep.txt"), b"keep").unwrap();
    std::fs::create_dir_all(&jails).unwrap();
    for link in [&workspace, &jail] {
        std::os::unix::fs::symlink(outside.path(), link).unwrap();
    }
    let app = app(state);

    assert!(reset(&app).await.removed);

    assert!(std::fs::symlink_metadata(&workspace).is_err());
    assert!(std::fs::symlink_metadata(&jail).is_err());
    assert_eq!(
        std::fs::read(outside.path().join("keep.txt")).unwrap(),
        b"keep"
    );
    let write = json!({"path": "new.txt", "content": "text"});
    assert_eq!(call(&app, "/v1/write", write).await.0, StatusCode::OK);
    assert!(workspace.join("new.txt").is_file());
}

/// Starts a reset and disconnects as soon as it holds the namespace.
async fn disconnected_reset(app: &Router, state: &AppState) {
    let key = crate::identity::namespace_storage_key("ns");
    let request = request_in_ns("/v1/reset", json!({}));
    let request = tokio::spawn(app.clone().oneshot(request));
    timeout(Duration::from_secs(5), async {
        while !state.namespace_gate.is_resetting(&key) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn reset_is_finished_after_the_client_disconnects() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let jail = state
        .workspace_root
        .join(".runtime-jails")
        .join(workspace.file_name().unwrap());
    std::fs::create_dir_all(jail.join("old")).unwrap();
    for directory in 0..100 {
        let directory = workspace.join(format!("old/{directory}"));
        std::fs::create_dir_all(&directory).unwrap();
        for file in 0..100 {
            std::fs::File::create(directory.join(file.to_string())).unwrap();
        }
    }
    let app = app(state.clone());
    disconnected_reset(&app, &state).await;

    let (status, body) = call(&app, "/v1/reset", json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "reset_in_progress");
    let write = json!({"path": "old/99/new", "content": "text"});
    assert_eq!(call(&app, "/v1/write", write).await.0, StatusCode::OK);

    state.background_tasks.close();
    state.background_tasks.wait().await;
    let files = walkdir::WalkDir::new(&workspace)
        .into_iter()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.path().to_path_buf())
        .collect::<Vec<_>>();
    assert_eq!(files, [workspace.join("old/99/new")]);
    assert!(!jail.exists());
    let trace = std::fs::read_to_string(state.trace_sink.path()).unwrap();
    assert_eq!(trace.matches("\"op\":\"reset\"").count(), 1, "{trace}");
    assert!(reset(&app).await.removed);
}

#[cfg(unix)]
#[tokio::test]
async fn failed_reset_is_in_the_trace_after_the_client_disconnects() {
    use std::os::unix::fs::PermissionsExt as _;

    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    std::fs::create_dir(&workspace).unwrap();
    for file in 0..1000 {
        std::fs::File::create(workspace.join(file.to_string())).unwrap();
    }
    let set_mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&state.workspace_root, mode).unwrap();
    };
    set_mode(0o500);
    let app = app(state.clone());
    disconnected_reset(&app, &state).await;
    state.background_tasks.close();
    state.background_tasks.wait().await;
    set_mode(0o700);

    let trace = std::fs::read_to_string(state.trace_sink.path()).unwrap();
    assert!(trace.contains("\"op\":\"reset\""), "{trace}");
    assert!(trace.contains("reset workspace failed"), "{trace}");
    assert!(workspace.exists());
}
