//! `/v1/list`, `/v1/stat`, `/v1/delete` and `/v1/move`.
use super::*;
use serde_json::Value;

/// Returns the body of a successful request.
async fn ok(app: &Router, path: &str, extra: Value) -> Value {
    let (status, body) = call(app, path, extra.clone()).await;
    assert_eq!(status, StatusCode::OK, "{path} {extra}: {body}");
    body
}

async fn code(app: &Router, path: &str, extra: Value) -> (u16, String) {
    let (status, body) = call(app, path, extra).await;
    let code = body["code"].as_str().unwrap_or_default().to_string();
    (status.as_u16(), code)
}

fn error(code: ErrorCode) -> (u16, String) {
    (code.status().as_u16(), code.as_str().to_string())
}

fn paths(body: &Value) -> Vec<&str> {
    body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap())
        .collect()
}

/// A workspace with the given files. Names that end with a slash become directories.
fn workspace_with(state: &AppState, files: &[(&str, &str)]) -> PathBuf {
    let workspace = test_workspace(state, "ns");
    std::fs::create_dir_all(&workspace).unwrap();
    for (name, content) in files {
        let path = workspace.join(name);
        if name.ends_with('/') {
            std::fs::create_dir_all(path).unwrap();
        } else {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
    }
    workspace
}

pub(super) fn is_empty(directory: &Path) -> bool {
    std::fs::read_dir(directory).is_ok_and(|mut entries| entries.next().is_none())
}

#[tokio::test]
async fn files_can_be_managed_without_bash() {
    let mut state = test_state();
    state.command_supervisor = None;
    state.bash_health = BashHealth::unavailable("bash unavailable", "test");
    workspace_with(
        &state,
        &[("a.txt", "one\n"), ("src/main.rs", "fn main() {}")],
    );
    let app = app(state);

    let list = ok(&app, "/v1/list", json!({})).await;
    assert_eq!(paths(&list), ["/workspace/a.txt", "/workspace/src"]);
    let [file, directory] = [&list["entries"][0], &list["entries"][1]];
    assert_eq!(file["type"], "file");
    assert_eq!(file["size"], 4);
    assert!(file["mtime_ms"].as_i64().unwrap() > 1_700_000_000_000);
    assert!(file.get("addressable").is_none());
    assert_eq!(directory["type"], "dir");
    assert!(directory.get("size").is_none());

    let moved = json!({"from": "a.txt", "to": "new/dir/b.txt"});
    assert_eq!(ok(&app, "/v1/move", moved).await["replaced"], false);
    let list = ok(&app, "/v1/list", json!({"recursive": true})).await;
    assert_eq!(
        paths(&list),
        [
            "/workspace/new",
            "/workspace/new/dir",
            "/workspace/new/dir/b.txt",
            "/workspace/src",
            "/workspace/src/main.rs"
        ]
    );
    assert_eq!(list["truncated"], false);

    let delete = json!({"path": "src/main.rs"});
    let deleted = ok(&app, "/v1/delete", delete.clone()).await;
    assert_eq!(
        deleted,
        json!({"ok": true, "removed": true, "bytes_freed": 12})
    );
    let deleted = ok(&app, "/v1/delete", delete).await;
    assert_eq!(
        deleted,
        json!({"ok": true, "removed": false, "bytes_freed": 0})
    );
    let list = ok(&app, "/v1/list", json!({"path": "src"})).await;
    assert_eq!(list, json!({"ok": true, "entries": [], "truncated": false}));
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_directories_are_not_shown_as_empty() {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::geteuid().is_root() {
        return;
    }
    let state = test_state();
    let workspace = workspace_with(&state, &[("a.txt", ""), ("locked/file", "")]);
    let app = app(state);
    // In the second case only the names can be read, but nothing about the files.
    for mode in [0o000, 0o400] {
        let set_mode = |mode| {
            let permissions = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(workspace.join("locked"), permissions).unwrap();
        };
        set_mode(mode);
        let tree = ok(&app, "/v1/list", json!({"recursive": true})).await;
        let page = ok(&app, "/v1/list", json!({})).await;
        let locked = code(&app, "/v1/list", json!({"path": "locked"})).await;
        set_mode(0o700);
        assert_eq!(paths(&tree), ["/workspace/a.txt", "/workspace/locked"]);
        assert_eq!(tree["truncated"], true, "{mode:o}");
        assert_eq!(paths(&page), paths(&tree));
        assert_eq!(page["truncated"], false);
        assert_eq!(locked, error(ErrorCode::PermissionDenied), "{mode:o}");
    }
}

#[tokio::test]
async fn pages_of_a_large_directory_are_complete() {
    let state = test_state();
    let workspace = workspace_with(&state, &[]);
    for index in 0..25_000 {
        std::fs::File::create(workspace.join(index.to_string())).unwrap();
    }
    let gate = state.namespace_gate.clone();
    let app = app(state);

    let mut found = Vec::new();
    let mut request = json!({"limit": 10_000});
    loop {
        let page = ok(&app, "/v1/list", request.clone()).await;
        found.extend(paths(&page).into_iter().map(str::to_string));
        assert_eq!(page["truncated"], page.get("next_cursor").is_some());
        let Some(cursor) = page.get("next_cursor") else {
            break;
        };
        request["cursor"] = cursor.clone();
    }
    assert!(found.is_sorted());
    found.dedup();
    assert_eq!(found.len(), 25_000);

    // The default for a page, and the limit of a recursive listing, which has no pages.
    let page = ok(&app, "/v1/list", json!({})).await;
    assert_eq!(paths(&page).len(), 1000);
    let tree = json!({"recursive": true, "limit": 1_000_000});
    let tree = ok(&app, "/v1/list", tree).await;
    assert_eq!(paths(&tree).len(), 10_000);
    assert_eq!(tree["truncated"], true);
    assert!(tree.get("next_cursor").is_none());

    let request = request_in_ns("/v1/list", json!({}));
    let task = tokio::spawn(app.clone().oneshot(request));
    let key = crate::identity::namespace_storage_key("ns");
    while gate.try_acquire_reset(&key).is_some() {
        tokio::task::yield_now().await;
    }
    task.abort();
    let _ = task.await;
    wait_until("a listing without a client ends", || {
        gate.try_acquire_reset(&key).is_some()
    })
    .await;
    // `test_state` leaves its directory behind, and these files would use up the inodes of /tmp.
    std::fs::remove_dir_all(workspace).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn every_name_is_listed_and_usable_paths_are_exact() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt as _};

    let state = test_state();
    let workspace = workspace_with(&state, &[("a.txt", "wrong"), ("a.txt ", "right")]);
    for name in [&b"c\\d"[..], b"\xff\xfe", b"\xff\xfd"] {
        std::fs::write(workspace.join(OsStr::from_bytes(name)), "x").unwrap();
    }
    let app = app(state);

    let mut entries = Vec::new();
    let mut request = json!({"limit": 2});
    loop {
        let page = ok(&app, "/v1/list", request.clone()).await;
        entries.extend(page["entries"].as_array().unwrap().clone());
        match page.get("next_cursor") {
            Some(cursor) => request["cursor"] = cursor.clone(),
            None => break,
        }
    }
    let shown = entries
        .iter()
        .map(|entry| {
            (
                entry["path"].as_str().unwrap(),
                entry.get("addressable").is_none(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        shown,
        [
            ("/workspace/a.txt", true),
            ("/workspace/a.txt /", true),
            ("/workspace/c\\d", false),
            ("/workspace/\u{fffd}\u{fffd}", false),
            ("/workspace/\u{fffd}\u{fffd}", false),
        ]
    );
    let read = ok(&app, "/v1/read", json!({"path": shown[1].0})).await;
    assert_eq!(read["content"], "right");
    assert_eq!(
        ok(&app, "/v1/delete", json!({"path": shown[1].0})).await["removed"],
        true
    );
    assert!(workspace.join("a.txt").exists());
}

#[tokio::test]
async fn listing_accepts_a_missing_workspace_but_no_other_missing_directory() {
    let mut state = test_state();
    let root = state.workspace_root.clone();
    state.skills_root = None;
    let app = app(state);
    for path in ["/workspace", ""] {
        let list = ok(&app, "/v1/list", json!({"path": path})).await;
        assert_eq!(list, json!({"ok": true, "entries": [], "truncated": false}));
    }
    assert_eq!(
        code(&app, "/v1/list", json!({"path": "missing"})).await,
        error(ErrorCode::PathNotFound)
    );
    assert_eq!(
        code(&app, "/v1/list", json!({"path": "/skills"})).await,
        error(ErrorCode::PathNotFound)
    );
    let stat = ok(&app, "/v1/stat", json!({"path": "missing/file"})).await;
    assert_eq!(stat, json!({"ok": true, "exists": false}));
    assert_eq!(
        ok(&app, "/v1/delete", json!({"path": "missing/file"})).await["removed"],
        false
    );
    assert_eq!(
        code(&app, "/v1/move", json!({"from": "missing", "to": "new"})).await,
        error(ErrorCode::PathNotFound)
    );
    assert!(is_empty(&root));
}

#[tokio::test]
async fn skills_can_be_listed_but_not_changed() {
    let state = test_state();
    let skills = state.skills_root.clone().unwrap();
    std::fs::create_dir(skills.join("demo")).unwrap();
    std::fs::write(skills.join("demo/SKILL.md"), "text").unwrap();
    std::fs::write(skills.join("demo/.env"), "SECRET=1").unwrap();
    workspace_with(&state, &[("a.txt", "text"), (".env", "own")]);
    let app = app(state);

    for recursive in [false, true] {
        let request = json!({"path": "/skills/demo", "recursive": recursive});
        assert_eq!(
            paths(&ok(&app, "/v1/list", request).await),
            ["/skills/demo/SKILL.md"]
        );
    }
    // Only the ones of skills are secret.
    assert_eq!(
        paths(&ok(&app, "/v1/list", json!({})).await),
        ["/workspace/.env", "/workspace/a.txt"]
    );
    let stat = ok(&app, "/v1/stat", json!({"path": "/skills/demo/SKILL.md"})).await;
    assert_eq!(stat["size"], 4);

    let forbidden = error(ErrorCode::PathNotAllowed);
    for (endpoint, request) in [
        ("/v1/stat", json!({"path": "/skills/demo/.env"})),
        ("/v1/delete", json!({"path": "/skills/demo/SKILL.md"})),
        (
            "/v1/move",
            json!({"from": "/skills/demo/SKILL.md", "to": "b"}),
        ),
        ("/v1/move", json!({"from": "a.txt", "to": "/skills/demo/b"})),
    ] {
        assert_eq!(
            code(&app, endpoint, request.clone()).await,
            forbidden,
            "{request}"
        );
    }
    assert!(skills.join("demo/SKILL.md").exists());
}

#[tokio::test]
async fn stat_describes_a_path() {
    let state = test_state();
    let workspace = workspace_with(&state, &[("a.txt", "text"), ("dir/", "")]);
    let app = app(state);
    let request = json!({"path": "a.txt", "sha256": true});
    let stat = ok(&app, "/v1/stat", request).await;
    assert_eq!(stat["exists"], true);
    assert_eq!(stat["type"], "file");
    assert_eq!(stat["size"], 4);
    assert_eq!(stat["executable"], false);
    assert_eq!(stat["sha256"], hash("text"));
    // The digest has the form that a write expects.
    let write = json!({"path": "a.txt", "content": "new", "expected_sha256": stat["sha256"]});
    ok(&app, "/v1/write", write).await;

    for path in ["dir", "/workspace"] {
        let request = json!({"path": path, "sha256": true});
        let stat = ok(&app, "/v1/stat", request).await;
        assert_eq!(stat["type"], "dir", "{path}");
        for field in ["size", "executable", "sha256"] {
            assert!(stat.get(field).is_none(), "{path} {field}");
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let file = workspace.join("a.txt");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", workspace.join("link")).unwrap();
        let stat = ok(&app, "/v1/stat", json!({"path": "a.txt"})).await;
        assert_eq!(stat["executable"], true);
        assert!(stat.get("sha256").is_none());
        let request = json!({"path": "link", "sha256": true});
        let stat = ok(&app, "/v1/stat", request).await;
        assert_eq!(stat["type"], "symlink");
        assert!(stat.get("sha256").is_none());
    }
    #[cfg(not(unix))]
    let _ = workspace;
}

#[cfg(unix)]
#[tokio::test]
async fn links_are_not_followed() {
    use std::os::unix::fs::symlink;

    let state = test_state();
    let outside = tempdir().unwrap();
    std::fs::write(outside.path().join("file"), "outside").unwrap();
    let workspace = workspace_with(&state, &[("a.txt", "text"), ("dir/", "")]);
    symlink(outside.path(), workspace.join("link")).unwrap();
    symlink(outside.path(), workspace.join("dir/link")).unwrap();
    symlink(outside.path().join("file"), workspace.join("filelink")).unwrap();
    let app = app(state);

    let forbidden = error(ErrorCode::PathNotAllowed);
    for (endpoint, request) in [
        ("/v1/list", json!({"path": "link"})),
        ("/v1/stat", json!({"path": "link/file"})),
        ("/v1/delete", json!({"path": "link/file"})),
        ("/v1/move", json!({"from": "link/file", "to": "b"})),
        ("/v1/move", json!({"from": "a.txt", "to": "link/b"})),
    ] {
        assert_eq!(
            code(&app, endpoint, request.clone()).await,
            forbidden,
            "{request}"
        );
    }
    let list = ok(&app, "/v1/list", json!({"recursive": true})).await;
    assert_eq!(
        paths(&list),
        [
            "/workspace/a.txt",
            "/workspace/dir",
            "/workspace/dir/link",
            "/workspace/filelink",
            "/workspace/link"
        ]
    );
    assert_eq!(list["entries"][2]["type"], "symlink");

    let moved = json!({"from": "filelink", "to": "moved"});
    ok(&app, "/v1/move", moved).await;
    assert!(workspace.join("moved").is_symlink());
    for request in [
        json!({"path": "moved"}),
        json!({"path": "link", "recursive": true}),
        json!({"path": "dir", "recursive": true}),
    ] {
        let deleted = ok(&app, "/v1/delete", request).await;
        assert_eq!(
            deleted,
            json!({"ok": true, "removed": true, "bytes_freed": 0})
        );
    }
    assert_eq!(paths(&ok(&app, "/v1/list", json!({})).await).len(), 1);
    assert_eq!(
        std::fs::read(outside.path().join("file")).unwrap(),
        b"outside"
    );
}

#[tokio::test]
async fn inexact_paths_delete_nothing() {
    let state = test_state();
    let workspace = workspace_with(&state, &[("a.txt", "text"), ("dir/a.txt", "text")]);
    let app = app(state);
    let invalid = error(ErrorCode::InvalidArgument);
    for path in [
        "",
        " ",
        ".",
        "/workspace",
        "/workspace/",
        "a.txt ",
        " a.txt",
        "a.txt\u{3000}",
        "a.txt\n",
        "dir\\a.txt",
    ] {
        let delete = json!({"path": path, "recursive": true});
        assert_eq!(code(&app, "/v1/delete", delete).await, invalid, "{path:?}");
        for request in [
            json!({"from": path, "to": "new"}),
            json!({"from": "a.txt", "to": path, "overwrite": true}),
        ] {
            assert_eq!(code(&app, "/v1/move", request).await, invalid, "{path:?}");
        }
    }
    for cwd in ["dir ", "/workspace\\dir"] {
        let delete = json!({"path": "a.txt", "cwd": cwd});
        assert_eq!(code(&app, "/v1/delete", delete).await, invalid, "{cwd:?}");
    }
    assert_eq!(
        code(&app, "/v1/delete", json!({"path": "dir"})).await,
        error(ErrorCode::WrongFileType)
    );
    assert!(workspace.join("a.txt").exists() && workspace.join("dir/a.txt").exists());

    let delete = json!({"path": "a.txt", "cwd": "dir"});
    ok(&app, "/v1/delete", delete).await;
    assert!(workspace.join("a.txt").exists() && !workspace.join("dir/a.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn directories_without_write_permission_can_be_deleted_and_moved() {
    use std::os::unix::fs::PermissionsExt as _;

    let state = test_state();
    let trash = state.workspace_root.join(".runtime-trash");
    let budget = state.workspace_budget.clone();
    let workspace = workspace_with(
        &state,
        &[("cache/mod/a.go", "text"), ("other/mod/a.go", "text")],
    );
    for directory in ["cache/mod", "other/mod"] {
        let mode = std::fs::Permissions::from_mode(0o555);
        std::fs::set_permissions(workspace.join(directory), mode).unwrap();
    }
    let app = app(state);

    ok(
        &app,
        "/v1/move",
        json!({"from": "cache/mod", "to": "moved/mod"}),
    )
    .await;
    let mode = std::fs::metadata(workspace.join("moved/mod"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o555);
    // Moves that fail keep the permissions too.
    let request = json!({"from": "moved/mod", "to": "other/mod"});
    assert_eq!(
        code(&app, "/v1/move", request).await,
        error(ErrorCode::DestinationExists)
    );
    let mode = std::fs::metadata(workspace.join("moved/mod"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o555);

    for path in ["moved/mod", "other"] {
        let request = json!({"path": path, "recursive": true});
        assert_eq!(ok(&app, "/v1/delete", request).await["bytes_freed"], 4);
        assert!(!workspace.join(path).exists());
    }
    assert_eq!(budget.used_bytes(), 0);
    wait_until("the trash is emptied", || is_empty(&trash)).await;
}

#[tokio::test]
async fn paths_with_an_active_upload_are_busy() {
    let state = test_state();
    let workspace = workspace_with(&state, &[("dir/sub/old", "text"), ("a.txt", "text")]);
    let app = app(state);
    let (upload, finish) = stalled_upload(&app, "ns", "dir/sub/new", 10).await;
    let temporary = std::fs::read_dir(workspace.join("dir/sub"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .find(|name| name.starts_with(".new."))
        .unwrap();
    // A command can use such a name too, and an old one can be left.
    let left = ".old.agent-runtime-0123456789abcdef.tmp";
    std::fs::write(workspace.join("dir/sub").join(left), "").unwrap();

    let busy = error(ErrorCode::DestinationBusy);
    let temporary = format!("dir/sub/{temporary}");
    for path in ["dir", "dir/sub", "dir/sub/new", &temporary] {
        let delete = json!({"path": path, "recursive": true});
        assert_eq!(code(&app, "/v1/delete", delete).await, busy, "{path}");
        let from = json!({"from": path, "to": "moved"});
        assert_eq!(code(&app, "/v1/move", from).await, busy, "{path}");
        let to = json!({"from": "a.txt", "to": path, "overwrite": true});
        assert_eq!(code(&app, "/v1/move", to).await, busy, "{path}");
    }
    for recursive in [false, true] {
        let request = json!({"path": "dir/sub", "recursive": recursive});
        assert_eq!(
            paths(&ok(&app, "/v1/list", request).await),
            [
                &format!("/workspace/dir/sub/{left}"),
                "/workspace/dir/sub/old"
            ]
        );
    }
    ok(&app, "/v1/delete", json!({"path": "dir/sub/old"})).await;

    drop(finish);
    assert_eq!(upload.await.unwrap(), StatusCode::OK);
    assert_eq!(
        std::fs::read(workspace.join("dir/sub/new")).unwrap(),
        b"uuuuuuuuuu"
    );
    ok(
        &app,
        "/v1/delete",
        json!({"path": "dir", "recursive": true}),
    )
    .await;
}

#[tokio::test]
async fn quota_is_free_after_a_delete_and_not_needed_for_a_move() {
    let mut state = test_state();
    state.workspace_budget = WorkspaceBudget::new(&state.workspace_root, 1000).unwrap();
    let budget = state.workspace_budget.clone();
    let app = app(state);
    let content = |bytes| "x".repeat(bytes);
    let (upload, finish) = stalled_upload(&app, "other", "file", 10).await;

    let write = |path: &str, bytes| json!({"path": path, "content": content(bytes)});
    ok(&app, "/v1/write", write("dir/big", 900)).await;
    ok(&app, "/v1/write", write("small", 50)).await;
    ok(
        &app,
        "/v1/move",
        json!({"from": "dir/big", "to": "dir/moved"}),
    )
    .await;
    assert_eq!(budget.used_bytes(), 950);
    assert_eq!(
        code(&app, "/v1/write", write("new", 900)).await,
        error(ErrorCode::QuotaExceeded)
    );
    let delete = json!({"path": "dir", "recursive": true});
    assert_eq!(ok(&app, "/v1/delete", delete).await["bytes_freed"], 900);
    ok(&app, "/v1/write", write("new", 900)).await;
    ok(&app, "/v1/delete", json!({"path": "new"})).await;
    assert_eq!(budget.used_bytes(), 50);

    ok(&app, "/v1/write", write("new", 10)).await;
    let replace = json!({"from": "new", "to": "small", "overwrite": true});
    assert_eq!(ok(&app, "/v1/move", replace).await["replaced"], true);
    assert_eq!(budget.used_bytes(), 10);
    drop(finish);
    assert_eq!(upload.await.unwrap(), StatusCode::OK);
}

#[cfg(unix)]
#[tokio::test]
async fn move_replaces_only_files_and_only_when_asked() {
    let state = test_state();
    let workspace = workspace_with(
        &state,
        &[("a", "a"), ("b", "b"), ("dir/file", "d"), ("empty/", "")],
    );
    let app = app(state);
    let occupied = error(ErrorCode::DestinationExists);
    for (from, to, overwrite) in [
        ("a", "b", false),
        ("a", "dir", false),
        ("a", "empty", true),
        ("dir", "b", true),
        ("dir", "empty", true),
        ("empty", "dir", false),
    ] {
        let request = json!({"from": from, "to": to, "overwrite": overwrite});
        assert_eq!(
            code(&app, "/v1/move", request).await,
            occupied,
            "{from} {to}"
        );
    }
    for (from, to) in [("a", "a"), ("dir", "dir/new"), ("dir", "./dir/file/x")] {
        let request = json!({"from": from, "to": to, "overwrite": true});
        assert_eq!(
            code(&app, "/v1/move", request).await,
            error(ErrorCode::InvalidArgument),
            "{from} {to}"
        );
    }
    assert_eq!(std::fs::read(workspace.join("b")).unwrap(), b"b");
    assert!(workspace.join("a").exists() && workspace.join("dir/file").exists());

    let request = json!({"from": "a", "to": "b", "overwrite": true});
    assert_eq!(ok(&app, "/v1/move", request).await["replaced"], true);
    assert_eq!(std::fs::read(workspace.join("b")).unwrap(), b"a");
    assert!(!workspace.join("a").exists());
    // Similar names are not below each other.
    ok(&app, "/v1/move", json!({"from": "dir", "to": "dir2"})).await;
    assert!(workspace.join("dir2/file").exists());

    // The system call does nothing for two names of one file.
    std::fs::hard_link(workspace.join("b"), workspace.join("c")).unwrap();
    let request = json!({"from": "b", "to": "c", "overwrite": true});
    ok(&app, "/v1/move", request).await;
    assert!(!workspace.join("b").exists() && workspace.join("c").exists());
}

/// Uploads, moves and deletes of the same directories must neither lose a file that was reported as
/// written nor count one wrongly.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn concurrent_changes_keep_the_size_correct() {
    let state = test_state();
    let budget = state.workspace_budget.clone();
    let root = state.workspace_root.clone();
    let workspace = workspace_with(&state, &[]);
    let app = app(state);
    let mut tasks = Vec::new();
    for worker in 0..4 {
        let app = app.clone();
        tasks.push(tokio::spawn(async move {
            for round in 0..60 {
                let path = format!("dir{}/{worker}", round % 2);
                let write = json!({"path": path, "content": "x".repeat(round)});
                ok(&app, "/v1/write", write).await;
            }
        }));
    }
    for worker in 0..2 {
        let app = app.clone();
        tasks.push(tokio::spawn(async move {
            for round in 0..60 {
                let source = format!("dir{}", round % 2);
                let target = format!("moved{worker}");
                let request = json!({"from": source, "to": target});
                let (status, body) = call(&app, "/v1/move", request).await;
                assert!(
                    status == StatusCode::OK
                        || ["path_not_found", "destination_busy", "destination_exists"]
                            .contains(&body["code"].as_str().unwrap()),
                    "{body}"
                );
                let request = json!({"path": target, "recursive": true});
                ok(&app, "/v1/delete", request).await;
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    // If the writes were always in the way of the moves, nothing has been in the trash yet.
    ok(
        &app,
        "/v1/write",
        json!({"path": "last/file", "content": "x"}),
    )
    .await;
    let delete = json!({"path": "last", "recursive": true});
    assert_eq!(ok(&app, "/v1/delete", delete).await["removed"], true);
    assert_eq!(budget.used_bytes(), quota::size_on_disk(&workspace));
    wait_until("the trash is emptied", || {
        is_empty(&root.join(".runtime-trash"))
    })
    .await;
}

/// Every write whose request succeeded can be read until somebody deletes it.
#[tokio::test(flavor = "multi_thread")]
async fn write_never_lands_in_a_deleted_directory() {
    let app = app(test_state());
    for round in 0..200 {
        let content = json!({"path": "dir/old", "content": "old"});
        ok(&app, "/v1/write", content).await;
        let write = json!({"path": "dir/new", "content": round.to_string()});
        let delete = json!({"path": "dir", "recursive": true});
        let (write, delete) = tokio::join!(
            tokio::spawn({
                let app = app.clone();
                async move { call(&app, "/v1/write", write).await }
            }),
            tokio::spawn({
                let app = app.clone();
                async move { call(&app, "/v1/delete", delete).await }
            }),
        );
        let ((write, body), (delete, _)) = (write.unwrap(), delete.unwrap());
        assert_eq!(write, StatusCode::OK, "{body}");
        let stat = ok(&app, "/v1/stat", json!({"path": "dir/new"})).await;
        if delete == StatusCode::CONFLICT {
            assert_eq!(stat["exists"], true);
        }
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn command_that_changes_a_deleted_directory_reaches_nothing_else() {
    let state = test_state();
    let trash = state.workspace_root.join(".runtime-trash");
    let outside = tempdir().unwrap();
    for index in 0..20 {
        std::fs::write(outside.path().join(index.to_string()), "").unwrap();
    }
    let workspace = workspace_with(&state, &[("dir/", "")]);
    let app = app(state);
    let command = format!(
        "cd dir; touch started; while ! test -e ../stop; do rm -rf swapped; mkdir swapped; \
         touch swapped/file; rm -rf swapped; ln -s '{}' swapped; \
         test -e /proc/self/cwd/started || break; done; true",
        outside.path().display()
    );
    let bash = tokio::spawn({
        let app = app.clone();
        async move { call(&app, "/v1/bash", json!({"command": command})).await }
    });
    wait_until("the command starts", || {
        workspace.join("dir/started").exists()
    })
    .await;
    ok(
        &app,
        "/v1/delete",
        json!({"path": "dir", "recursive": true}),
    )
    .await;
    assert!(!workspace.join("dir").exists());
    assert_eq!(bash.await.unwrap().0, StatusCode::OK);
    wait_until("the trash is emptied", || is_empty(&trash)).await;
    for index in 0..20 {
        assert!(outside.path().join(index.to_string()).exists());
    }
}

#[tokio::test]
async fn proot_command_in_a_deleted_directory_sees_no_other_namespace() {
    if !proot_available() {
        return;
    }
    let mut state = test_state();
    state.bash_sandbox.effective = BashSandboxMode::Proot;
    let other = test_workspace(&state, "other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("secret.txt"), "secret").unwrap();
    let workspace = workspace_with(&state, &[("dir/", "")]);
    let key = other.file_name().unwrap().to_str().unwrap().to_string();
    let app = app(state);
    let command = format!(
        "cd dir; touch started; until test -e /workspace/deleted; do sleep 0.01; done; \
         ls -a .. ../..; cat ../{key}/secret.txt ../../{key}/secret.txt; true"
    );
    let bash = tokio::spawn({
        let app = app.clone();
        async move { call(&app, "/v1/bash", json!({"command": command})).await }
    });
    wait_until("the command starts", || {
        workspace.join("dir/started").exists()
    })
    .await;
    let delete = json!({"path": "dir", "recursive": true});
    ok(&app, "/v1/delete", delete).await;
    std::fs::write(workspace.join("deleted"), "").unwrap();
    let (status, body) = bash.await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let output = body.to_string();
    assert!(!output.contains(&format!("\\n{key}")), "{output}");
    assert!(!output.contains("\"secret"), "{output}");
}
