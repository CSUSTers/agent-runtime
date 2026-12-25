//! What happens to a workspace while a command of /v1/exec runs in it.
use super::{
    workspaces::{TTL, admin_call, admin_request, admin_state, metadata_path, set_last_use},
    *,
};
use crate::{identity::namespace_storage_key, workspaces::delete_expired};
use serde_json::Value;

async fn start(app: &Router, command: &str) -> Value {
    let (status, exec) = call(app, "/v1/exec", json!({ "command": command })).await;
    assert_eq!(status, 200, "{exec}");
    exec["exec_id"].clone()
}

async fn stop(app: &Router, id: &Value) {
    let (status, body) = call(app, "/v1/exec/stop", json!({ "exec_id": id })).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "exited", "{body}");
}

async fn wait_for(path: PathBuf) {
    wait_until(&format!("{} exists", path.display()), || path.exists()).await;
}

#[tokio::test]
async fn files_of_an_exec_count_while_it_runs_and_after_its_end() {
    let mut state = test_state();
    state.workspace_budget = WorkspaceBudget::new(&state.workspace_root, 1000).unwrap();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let write = |path: &'static str, bytes: usize| {
        let body = json!({"path": path, "content": "x".repeat(bytes)});
        let app = app.clone();
        async move { call(&app, "/v1/write", body).await.0 }
    };
    // The size of the namespace is known now.
    assert_eq!(write("first", 1).await, 200);

    let id = start(
        &app,
        "head -c 900 /dev/zero > big; touch written; \
         until test -e go; do sleep 0.01; done; rm big; touch removed; sleep 1000",
    )
    .await;
    wait_for(workspace.join("written")).await;
    assert_eq!(write("second", 200).await, 409);
    assert_eq!(write("go", 0).await, 200);
    wait_for(workspace.join("removed")).await;
    assert_eq!(write("second", 200).await, 200);

    std::fs::write(workspace.join("late"), [0; 700]).unwrap();
    stop(&app, &id).await;
    assert_eq!(write("third", 200).await, 409);
}

#[tokio::test]
async fn use_by_an_exec_is_recorded_at_its_start_and_end() {
    let state = admin_state();
    let app = app(state.clone());
    let id = start(&app, "sleep 1000").await;
    let ns = json!({"namespace": "ns"});
    let (_, list) = admin_call(&app, "/v1/workspaces/list", ns).await;
    assert_eq!(list["workspaces"][0]["namespace"], "ns", "{list}");
    assert_eq!(list["workspaces"][0]["active"], true, "{list}");

    // As if the start was long ago.
    let key = namespace_storage_key("ns");
    state.last_use.forget(&state.workspace_root, &key).unwrap();
    stop(&app, &id).await;
    assert!(metadata_path(&state, "ns").exists());
}

#[tokio::test]
async fn running_exec_prevents_the_deletion_of_its_workspace() {
    let state = admin_state();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let id = start(&app, "touch file; sleep 1000").await;
    wait_for(workspace.join("file")).await;

    let delete = "/v1/workspaces/delete";
    let ns = json!({"namespace": "ns"});
    let (status, body) = admin_call(&app, delete, ns.clone()).await;
    assert_eq!((status, &body["code"]), (409, &json!("namespace_active")));
    assert_eq!(body["exec_ids"], json!([id]));
    assert!(workspace.join("file").exists());

    stop(&app, &id).await;
    let (status, body) = admin_call(&app, delete, ns).await;
    assert_eq!((status, &body["removed"]), (200, &json!(true)));
    // The next user of the name must not see what the old one did.
    let (_, list) = call(&app, "/v1/exec/list", json!({})).await;
    assert_eq!(list["execs"], json!([]));
    let (status, body) = call(&app, "/v1/exec/output", json!({ "exec_id": id })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "exec_not_found");
}

#[tokio::test]
async fn workspace_expires_only_after_the_end_of_its_exec() {
    let state = admin_state();
    let workspace = test_workspace(&state, "ns");
    let app = app(state.clone());
    let id = start(&app, "sleep 1000").await;
    let old = TTL + Duration::from_secs(5);

    set_last_use(&state, "ns", old);
    delete_expired(&state, TTL).await;
    assert!(workspace.exists());
    // The time starts again, so the workspace does not expire right after a long command.
    let metadata = std::fs::metadata(metadata_path(&state, "ns")).unwrap();
    assert!(metadata.modified().unwrap().elapsed().unwrap_or_default() < TTL);

    stop(&app, &id).await;
    set_last_use(&state, "ns", old);
    delete_expired(&state, TTL).await;
    assert!(!workspace.exists());
    let (_, list) = call(&app, "/v1/exec/list", json!({})).await;
    assert_eq!(list["execs"], json!([]));
}

#[tokio::test]
async fn workspace_is_exported_while_an_exec_runs() {
    let state = admin_state();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let id = start(&app, "echo content > file; touch written; sleep 1000").await;
    wait_for(workspace.join("written")).await;

    let export = admin_request("/v1/workspaces/export", json!({"namespace": "ns"}));
    let response = app.clone().oneshot(export).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let archive = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let mut archive = tar::Archive::new(archive.as_ref());
    let files = archive
        .entries()
        .unwrap()
        .map(|entry| entry.unwrap().path().unwrap().display().to_string())
        .collect::<Vec<_>>();
    assert!(files.iter().any(|path| path.ends_with("file")), "{files:?}");

    let (_, output) = call(&app, "/v1/exec/output", json!({ "exec_id": id })).await;
    assert_eq!(output["state"], "running");
    stop(&app, &id).await;
}
