//! `/v1/workspaces/*` and the deletion of unused workspaces.
use super::*;
use crate::{identity::namespace_storage_key, workspaces::delete_expired};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) const TTL: Duration = Duration::from_secs(600);

pub(super) fn admin_state() -> AppState {
    let mut state = test_state();
    state.admin_token = Some(SecretString::new("admin"));
    state
}

pub(super) fn admin_request(path: &str, body: Value) -> Request<Body> {
    let mut request = request_with_json(path, body);
    let token = "Bearer admin".parse().unwrap();
    request.headers_mut().insert(header::AUTHORIZATION, token);
    request
}

pub(super) async fn admin_call(app: &Router, path: &str, body: Value) -> (u16, Value) {
    let response = app.clone().oneshot(admin_request(path, body)).await;
    let response = response.unwrap();
    (response.status().as_u16(), error_body(response).await)
}

async fn list(app: &Router, body: Value) -> Vec<Value> {
    let (status, body) = admin_call(app, "/v1/workspaces/list", body).await;
    assert_eq!(status, 200, "{body}");
    body["workspaces"].as_array().unwrap().clone()
}

async fn write(app: &Router, namespace: &str, path: &str, content: &str) {
    let body = json!({"namespace": namespace, "path": path, "content": content});
    assert_eq!(call(app, "/v1/write", body).await.0, StatusCode::OK);
}

pub(super) fn metadata_path(state: &AppState, namespace: &str) -> PathBuf {
    let name = format!("{}.json", namespace_storage_key(namespace));
    state.workspace_root.join(".runtime-meta").join(name)
}

pub(super) fn set_last_use(state: &AppState, namespace: &str, age: Duration) {
    std::fs::File::open(metadata_path(state, namespace))
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
}

fn age(state: &AppState, namespace: &str) -> Duration {
    let metadata = std::fs::metadata(metadata_path(state, namespace)).unwrap();
    metadata.modified().unwrap().elapsed().unwrap_or_default()
}

/// The same files after a restart.
fn restarted(state: &AppState) -> AppState {
    let mut state = state.clone();
    state.last_use = Default::default();
    state
}

#[tokio::test]
async fn admin_endpoints_need_their_own_token() {
    let mut state = test_state();
    state.auth = RuntimeAuth::Token(SecretString::new("normal"));
    let routes = crate::http::admin_routes();
    assert_eq!(routes.len(), 3);
    let request = |path: &str, token: &str| {
        // This body never arrives.
        let body = futures_util::stream::pending::<Result<bytes::Bytes, std::io::Error>>();
        Request::builder()
            .method("POST")
            .uri(path)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from_stream(body))
            .unwrap()
    };
    let without = app(state.clone());
    state.admin_token = Some(SecretString::new("admin"));
    let with = app(state);
    for (path, _) in routes {
        for token in ["normal", "admin", ""] {
            let response = without.clone().oneshot(request(path, token)).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path} {token}");
        }
        for token in ["normal", ""] {
            let response = with.clone().oneshot(request(path, token)).await.unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{path} {token}"
            );
        }
    }
    let response = with.oneshot(request("/v1/read", "admin")).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn workspaces_are_listed_with_what_is_known_about_them() {
    let state = admin_state();
    let app = app(state.clone());
    let start = SystemTime::now() - Duration::from_secs(2);
    write(&app, "first", "a", "12345").await;
    // Commands cannot give a workspace another name.
    write(&app, "second", ".runtime-meta/x.json", "{}").await;
    for other in ["not-a-hash", &"A".repeat(64)] {
        std::fs::create_dir(state.workspace_root.join(other)).unwrap();
    }
    // Reading does not create anything.
    let read = json!({"namespace": "third", "path": "a"});
    let (status, _) = call(&app, "/v1/read", read).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!metadata_path(&state, "third").exists());

    let mut workspaces = list(&app, json!({"usage": true})).await;
    workspaces.sort_by_key(|workspace| workspace["namespace"].to_string());
    assert_eq!(workspaces.len(), 2);
    let start = start.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
    for (workspace, (name, bytes)) in workspaces.iter().zip([("first", 5), ("second", 2)]) {
        assert_eq!(workspace["namespace"], name);
        assert_eq!(workspace["namespace_hash"], namespace_storage_key(name));
        assert_eq!(workspace["bytes"], bytes);
        assert_eq!(workspace["active"], false);
        for time in ["created_at_ms", "last_used_at_ms"] {
            assert!(workspace[time].as_u64().unwrap() >= start, "{workspace}");
        }
    }

    let key = namespace_storage_key("first");
    let lease = state.namespace_gate.acquire_use(&key).await;
    for one in [
        json!({"namespace": "first"}),
        json!({"namespace_hash": key}),
    ] {
        let workspaces = list(&app, one).await;
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0]["namespace"], "first");
        assert_eq!(workspaces[0]["active"], true);
        assert!(workspaces[0].get("bytes").is_none());
    }
    drop(lease);
    assert!(list(&app, json!({"namespace": "third"})).await.is_empty());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let path = metadata_path(&state, "first");
        for (path, mode) in [(path.parent().unwrap(), 0o700), (&path, 0o600)] {
            let metadata = std::fs::metadata(path).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o777, mode);
        }
    }
}

#[tokio::test]
async fn pages_contain_every_workspace_once() {
    let app = app(admin_state());
    for index in 0..7 {
        write(&app, &index.to_string(), "a", "").await;
    }
    let mut names = Vec::new();
    let mut request = json!({"limit": 3});
    loop {
        let (status, page) = admin_call(&app, "/v1/workspaces/list", request.clone()).await;
        assert_eq!(status, 200, "{page}");
        for workspace in page["workspaces"].as_array().unwrap() {
            names.push(workspace["namespace"].as_str().unwrap().to_string());
        }
        match page.get("next_cursor") {
            Some(cursor) => request["cursor"] = cursor.clone(),
            None => break,
        }
    }
    names.sort();
    assert_eq!(names, ["0", "1", "2", "3", "4", "5", "6"]);
    for invalid in [
        json!({"limit": 0}),
        json!({"cursor": "x"}),
        json!({"namespace": " "}),
        json!({"namespace": "a", "namespace_hash": namespace_storage_key("a")}),
    ] {
        let (status, body) = admin_call(&app, "/v1/workspaces/list", invalid).await;
        assert_eq!((status, &body["code"]), (400, &json!("invalid_argument")));
    }
}

#[tokio::test]
async fn use_is_recorded_at_most_once_a_minute() {
    let state = admin_state();
    let first = app(state.clone());
    write(&first, "ns", "a", "").await;
    set_last_use(&state, "ns", Duration::from_secs(5000));
    write(&first, "ns", "a", "").await;
    assert!(age(&state, "ns") > Duration::from_secs(4000));

    // A command and a request that changes nothing count as well.
    for (path, field) in [("/v1/bash", "command"), ("/v1/list", "path")] {
        set_last_use(&state, "ns", Duration::from_secs(5000));
        let value = if field == "path" {
            "/workspace"
        } else {
            "true"
        };
        let (status, _) = call(&app(restarted(&state)), path, json!({field: value})).await;
        assert_eq!(status, StatusCode::OK);
        assert!(age(&state, "ns") < Duration::from_secs(100), "{path}");
    }
}

#[tokio::test]
async fn metadata_that_cannot_be_written_does_not_prevent_requests() {
    let state = admin_state();
    std::fs::write(state.workspace_root.join(".runtime-meta"), "").unwrap();
    write(&app(state), "ns", "a", "").await;
}

#[tokio::test]
async fn workspace_is_deleted_with_its_metadata() {
    let state = admin_state();
    let app = app(state.clone());
    let delete = "/v1/workspaces/delete";
    for request in [
        json!({"namespace": "ns"}),
        json!({"namespace_hash": namespace_storage_key("ns")}),
    ] {
        // The second round shows that the use is recorded again.
        write(&app, "ns", "dir/a", "text").await;
        assert!(metadata_path(&state, "ns").exists());
        let (status, body) = admin_call(&app, delete, request.clone()).await;
        assert_eq!((status, &body["removed"]), (200, &json!(true)));
        assert!(!test_workspace(&state, "ns").exists());
        assert!(!metadata_path(&state, "ns").exists());
        let (status, body) = admin_call(&app, delete, request).await;
        assert_eq!((status, &body["removed"]), (200, &json!(false)));
    }

    write(&app, "ns", "a", "text").await;
    let key = namespace_storage_key("ns");
    let lease = state.namespace_gate.acquire_use(&key).await;
    let (status, body) = admin_call(&app, delete, json!({"namespace": "ns"})).await;
    assert_eq!((status, &body["code"]), (409, &json!("namespace_active")));
    drop(lease);
    let (status, _) = call(&app, "/v1/reset", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!metadata_path(&state, "ns").exists());
}

#[tokio::test]
async fn hash_cannot_name_another_directory() {
    let state = admin_state();
    let root = &state.workspace_root;
    let app = app(state.clone());
    write(&app, "ns", "a", "text").await;
    std::fs::create_dir_all(root.join(".runtime-jails/x")).unwrap();
    let key = namespace_storage_key("ns");
    for hash in [
        "",
        ".",
        "..",
        ".runtime-jails",
        &key[1..],
        &format!("{key}0"),
        &key.to_uppercase(),
        &format!("{}/a", &key[..62]),
        &format!(" {}", &key[1..]),
    ] {
        for path in ["list", "delete", "export"] {
            let path = format!("/v1/workspaces/{path}");
            let (status, body) = admin_call(&app, &path, json!({"namespace_hash": hash})).await;
            assert_eq!(
                (status, &body["code"]),
                (400, &json!("invalid_argument")),
                "{path} {hash:?}"
            );
        }
    }
    let (status, _) = admin_call(&app, "/v1/workspaces/delete", json!({})).await;
    assert_eq!(status, 400);
    assert!(root.join(".runtime-jails/x").exists());
    assert!(test_workspace(&state, "ns").join("a").exists());
}

#[tokio::test]
async fn only_unused_workspaces_expire() {
    let state = admin_state();
    let app = app(state.clone());
    for namespace in ["old", "recent", "active", "future"] {
        write(&app, namespace, "a", "text").await;
    }
    for namespace in ["old", "active"] {
        set_last_use(&state, namespace, TTL + Duration::from_secs(5));
    }
    set_last_use(&state, "recent", TTL - Duration::from_secs(50));
    std::fs::File::open(metadata_path(&state, "future"))
        .unwrap()
        .set_modified(SystemTime::now() + 2 * TTL)
        .unwrap();
    let lease = state
        .namespace_gate
        .acquire_use(&namespace_storage_key("active"))
        .await;

    delete_expired(&state, TTL).await;
    assert!(!test_workspace(&state, "old").exists());
    assert!(!metadata_path(&state, "old").exists());
    for namespace in ["recent", "active", "future"] {
        assert!(
            test_workspace(&state, namespace).join("a").exists(),
            "{namespace}"
        );
    }
    // It was in use until now.
    drop(lease);
    delete_expired(&state, TTL).await;
    assert!(test_workspace(&state, "active").exists());
    assert_eq!(state.workspace_budget.used_bytes(), 12);
    let trace = std::fs::read_to_string(state.trace_sink.path()).unwrap();
    assert_eq!(trace.matches("\"op\":\"expire\"").count(), 1, "{trace}");
    assert!(trace.contains(&namespace_storage_key("old")));
}

#[tokio::test]
async fn workspace_of_an_older_version_expires_after_it_was_seen() {
    let state = admin_state();
    let workspace = test_workspace(&state, "ns");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("a"), "text").unwrap();
    delete_expired(&state, TTL).await;
    assert!(workspace.exists());
    let workspaces = list(&app(state.clone()), json!({})).await;
    assert_eq!(workspaces[0]["namespace"], "");
    let created = workspaces[0]["created_at_ms"].clone();

    // Neither a restart nor a listing begins the time again.
    set_last_use(&state, "ns", TTL - Duration::from_secs(50));
    let state = restarted(&state);
    delete_expired(&state, TTL).await;
    list(&app(state.clone()), json!({"usage": true})).await;
    assert!(age(&state, "ns") > TTL / 2);

    write(&app(state.clone()), "ns", "b", "").await;
    let workspaces = list(&app(state.clone()), json!({})).await;
    assert_eq!(workspaces[0]["namespace"], "ns");
    assert_eq!(workspaces[0]["created_at_ms"], created);

    set_last_use(&state, "ns", TTL + Duration::from_secs(5));
    delete_expired(&restarted(&state), TTL).await;
    assert!(!workspace.exists());
}

#[cfg(target_os = "linux")]
mod export {
    use super::*;
    use std::{
        collections::BTreeMap,
        ffi::OsStr,
        io::{Read as _, Write as _},
        os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _, fs::symlink},
        process::Command,
    };
    use tar::EntryType;

    async fn export(app: &Router) -> axum::response::Response {
        let request = admin_request("/v1/workspaces/export", json!({"namespace": "ns"}));
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/x-tar"
        );
        response
    }

    /// Path to type, mode and content or target.
    type Entries = BTreeMap<PathBuf, (EntryType, u32, Vec<u8>)>;

    fn entries(archive: &[u8]) -> Entries {
        tar::Archive::new(archive)
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let mut content = Vec::new();
                entry.read_to_end(&mut content).unwrap();
                if let Some(target) = entry.link_name().unwrap() {
                    content = target.as_os_str().as_bytes().to_vec();
                }
                let header = entry.header();
                let kind = (header.entry_type(), header.mode().unwrap());
                (
                    entry.path().unwrap().into_owned(),
                    (kind.0, kind.1, content),
                )
            })
            .collect()
    }

    async fn wait_for_trace(state: &AppState) -> Value {
        timeout(Duration::from_secs(10), async {
            loop {
                let trace = std::fs::read_to_string(state.trace_sink.path()).unwrap();
                if let Some(record) = trace
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .find(|record| record["op"] == "export")
                {
                    return record;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn archive_contains_the_whole_workspace() {
        let state = admin_state();
        let app = app(state.clone());
        let workspace = test_workspace(&state, "ns");
        let long = format!("{}/{}", "d".repeat(200), "f".repeat(200));
        for path in ["a.txt", "dir/sub/b", &long] {
            write(&app, "ns", path, path).await;
        }
        std::fs::set_permissions(
            workspace.join("a.txt"),
            std::fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        std::fs::create_dir(workspace.join("empty")).unwrap();
        let bytes = OsStr::from_bytes(b"\xff\\ ");
        std::fs::write(workspace.join(bytes), "bytes").unwrap();
        symlink("/etc/passwd", workspace.join("link")).unwrap();
        symlink("x".repeat(300), workspace.join("dir/long link")).unwrap();
        let fifo = Command::new("mkfifo").arg(workspace.join("fifo")).status();
        assert!(fifo.unwrap().success());
        let _socket = std::os::unix::net::UnixListener::bind(workspace.join("socket")).unwrap();
        let _upload = state
            .workspace_budget
            .begin_replace(workspace.join("upload"))
            .unwrap();
        std::fs::write(workspace.join(_upload.temporary_name()), "part").unwrap();

        let archive = to_bytes(export(&app).await.into_body(), usize::MAX);
        let mut entries = entries(&archive.await.unwrap());
        let mut take = |path: &OsStr| {
            let (kind, mode, content) = entries.remove(Path::new(path)).unwrap();
            (kind, mode, String::from_utf8(content).unwrap())
        };
        let (kind, mode, content) = take(OsStr::new("a.txt"));
        assert_eq!(
            (kind, mode, &*content),
            (EntryType::Regular, 0o755, "a.txt")
        );
        assert_eq!(take(OsStr::new("dir/sub/b")).2, "dir/sub/b");
        assert_eq!(take(OsStr::new(&long)).2, long);
        assert_eq!(take(bytes).2, "bytes");
        let (kind, _, target) = take(OsStr::new("link"));
        assert_eq!((kind, &*target), (EntryType::Symlink, "/etc/passwd"));
        assert_eq!(take(OsStr::new("dir/long link")).2, "x".repeat(300));
        for directory in ["empty", "dir", "dir/sub", &"d".repeat(200)] {
            assert_eq!(take(OsStr::new(directory)).0, EntryType::Directory);
        }
        assert!(entries.is_empty(), "{entries:?}");
        let trace = wait_for_trace(&state).await;
        assert_eq!(
            (&trace["ok"], &trace["truncated"]),
            (&json!(true), &json!(false))
        );
    }

    #[tokio::test]
    async fn directories_without_write_permission_can_be_restored() {
        let state = admin_state();
        let app = app(state.clone());
        let files = ["a/x/file", "a/y/file", "b/x/file", "b/y/file"];
        for path in files {
            write(&app, "ns", path, path).await;
        }
        let set_modes = |root: &Path, old, new| {
            // The mode of a directory must allow changing the ones below it.
            for path in ["a/x", "a/y", "a", "b/x", "b/y", "b"] {
                let path = root.join(path);
                let mode = std::fs::metadata(&path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, old, "{}", path.display());
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(new)).unwrap();
            }
        };
        let workspace = test_workspace(&state, "ns");
        set_modes(&workspace, 0o755, 0o555);
        let archive = to_bytes(export(&app).await.into_body(), usize::MAX);
        let archive = archive.await.unwrap();
        set_modes(&workspace, 0o555, 0o755);

        // GNU tar restores the mode of a directory as soon as something outside of it follows.
        let paths = tar::Archive::new(&*archive)
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().into_owned())
            .collect::<Vec<_>>();
        for (index, path) in paths.iter().enumerate() {
            let below = |other: &&PathBuf| *other != path && other.starts_with(path);
            let following = paths[index + 1..].iter().take_while(below);
            assert_eq!(following.count(), paths.iter().filter(below).count());
        }

        let version = Command::new("tar").arg("--version").output();
        if !version.is_ok_and(|output| output.stdout.starts_with(b"tar (GNU tar)")) {
            let _ = writeln!(std::io::stderr(), "SKIP: GNU tar is not installed");
            return;
        }
        let target = tempfile::tempdir().unwrap();
        std::fs::write(target.path().join("archive"), &archive).unwrap();
        let tar = Command::new("tar")
            .args(["-xpf", "archive"])
            .current_dir(target.path())
            .output()
            .unwrap();
        assert!(tar.status.success(), "{tar:?}");
        for path in files {
            let content = std::fs::read_to_string(target.path().join(path));
            assert_eq!(content.unwrap(), path);
        }
        set_modes(target.path(), 0o555, 0o755);
    }

    #[tokio::test]
    async fn missing_workspace_cannot_be_exported() {
        let state = admin_state();
        let app = app(state.clone());
        let request = json!({"namespace": "ns"});
        let (status, body) = admin_call(&app, "/v1/workspaces/export", request).await;
        assert_eq!((status, &body["code"]), (400, &json!("path_not_found")));
        assert_eq!(wait_for_trace(&state).await["code"], "path_not_found");
    }

    #[tokio::test]
    async fn file_that_shrinks_does_not_damage_the_archive() {
        use http_body_util::BodyExt as _;

        const SIZE: usize = 5_000_000;
        let state = admin_state();
        let app = app(state.clone());
        write(&app, "ns", "small", "text").await;
        let file = test_workspace(&state, "ns").join("big");
        std::fs::write(&file, vec![b'a'; SIZE]).unwrap();

        let mut body = export(&app).await.into_body();
        let mut archive = body.frame().await.unwrap().unwrap().into_data().unwrap();
        // The namespace stays locked, but not for other requests.
        let (status, _) = call(&app, "/v1/reset", json!({})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        write(&app, "ns", "small", "text").await;
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(1_000_000)
            .unwrap();
        archive = [archive, body.collect().await.unwrap().to_bytes()]
            .concat()
            .into();
        let entries = entries(&archive);
        assert_eq!(entries.len(), 2);
        let content = &entries[Path::new("big")].2;
        assert_eq!(content.len(), SIZE);
        assert_eq!(content.last(), Some(&0));
    }

    #[tokio::test]
    async fn disconnected_client_ends_the_export() {
        let state = admin_state();
        let app = app(state.clone());
        write(&app, "ns", "a", "").await;
        std::fs::File::create(test_workspace(&state, "ns").join("sparse"))
            .unwrap()
            .set_len(1 << 40)
            .unwrap();
        drop(export(&app).await);
        assert_eq!(wait_for_trace(&state).await["ok"], false);
        // The thread that wrote the archive has ended.
        let key = namespace_storage_key("ns");
        assert!(state.namespace_gate.try_acquire_reset(&key).is_some());
    }

    #[tokio::test]
    async fn unreadable_content_is_missing_and_the_trace_says_so() {
        let state = admin_state();
        let app = app(state.clone());
        for path in ["a", "locked", "dir/b"] {
            write(&app, "ns", path, "text").await;
        }
        let workspace = test_workspace(&state, "ns");
        let set_mode = |path, mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(workspace.join(path), mode).unwrap();
        };
        set_mode("locked", 0);
        set_mode("dir", 0);
        let archive = to_bytes(export(&app).await.into_body(), usize::MAX);
        let archive = archive.await.unwrap();
        set_mode("dir", 0o700);
        let entries = entries(&archive);
        assert_eq!(
            entries.keys().collect::<Vec<_>>(),
            [Path::new("a"), Path::new("dir")]
        );
        assert_eq!(entries[Path::new("dir")].1, 0);
        assert_eq!(wait_for_trace(&state).await["truncated"], true);
    }
}
