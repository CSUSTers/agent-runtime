use super::*;

async fn reset(app: &Router) -> ResetResponse {
    let response = app
        .clone()
        .oneshot(request_with_json(
            "/v1/reset",
            json!({"namespace": "ns", "run_id": "run"}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&body).unwrap()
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
    let write = app
        .oneshot(request_with_json(
            "/v1/write",
            json!({"namespace": "ns", "run_id": "run", "path": "new.txt", "content": "text"}),
        ))
        .await
        .unwrap();
    assert_eq!(write.status(), StatusCode::OK);
    assert!(workspace.join("new.txt").is_file());
}
