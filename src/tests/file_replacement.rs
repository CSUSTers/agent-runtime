use super::*;

async fn write_bytes(
    app: &Router,
    path: &str,
    content: &'static str,
    expected_sha256: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    let mut request = upload("ns", path, Body::from(content));
    if let Some(expected) = expected_sha256 {
        let headers = request.headers_mut();
        headers.insert("x-runtime-expected-sha256", expected.parse().unwrap());
    }
    let response = app.clone().oneshot(request).await.unwrap();
    (response.status(), error_body(response).await)
}

/// Replaces the content `old\n` with `new\n`.
async fn replace(
    app: &Router,
    endpoint: &str,
    path: &str,
    expected_sha256: Option<&str>,
) -> (StatusCode, serde_json::Value) {
    match endpoint {
        "/v1/write_bytes" => write_bytes(app, path, "new\n", expected_sha256).await,
        "/v1/write" => {
            let body =
                json!({"path": path, "content": "new\n", "expected_sha256": expected_sha256});
            call(app, endpoint, body).await
        }
        "/v1/edit" => {
            let patch = "@@ -1 +1 @@\n-old\n+new\n";
            let body = json!({"path": path, "patch": patch, "expected_sha256": expected_sha256});
            call(app, endpoint, body).await
        }
        _ => unreachable!(),
    }
}

const ENDPOINTS: [&str; 3] = ["/v1/write", "/v1/edit", "/v1/write_bytes"];

fn workspace_with_old_file(state: &AppState) -> PathBuf {
    let workspace = test_workspace(state, "ns");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("a.txt"), b"old\n").unwrap();
    workspace
}

fn names(directory: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn sha256(content: &str) -> String {
    hex_string(&Sha256::digest(content.as_bytes()))
}

#[tokio::test]
async fn busy_file_can_be_read_but_only_replaced_afterwards() {
    for endpoint in ENDPOINTS {
        let state = test_state();
        let workspace = workspace_with_old_file(&state);
        std::fs::write(workspace.join("other.txt"), b"old\n").unwrap();
        let other_writer = state
            .workspace_budget
            .begin_replace(workspace.join("a.txt"))
            .unwrap();
        let app = app(state);

        let (status, body) = replace(&app, endpoint, "a.txt", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{endpoint}");
        assert_eq!(body["code"], "destination_busy", "{endpoint}");
        let (_, body) = call(&app, "/v1/read", json!({"path": "a.txt"})).await;
        assert_eq!(body["content"], "old\n", "{endpoint}");
        let (status, _) = replace(&app, endpoint, "other.txt", None).await;
        assert_eq!(status, StatusCode::OK, "{endpoint}");

        drop(other_writer);
        let (status, body) = replace(&app, endpoint, "a.txt", None).await;
        assert_eq!(status, StatusCode::OK, "{endpoint}: {body}");
        assert_eq!(body["sha256"], sha256("new\n"), "{endpoint}");
        assert_eq!(names(&workspace), ["a.txt", "other.txt"], "{endpoint}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn parallel_edits_of_one_file_do_not_lose_a_change() {
    let state = test_state();
    let workspace = workspace_with_old_file(&state);
    let app = app(state);
    let lines = (0..4000)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    for _ in 0..20 {
        std::fs::write(workspace.join("a.txt"), &lines).unwrap();
        let edits = [2, 3999].map(|line| {
            let app = app.clone();
            let index = line - 1;
            let patch = format!("@@ -{line} +{line} @@\n-line {index}\n+edited {index}\n");
            tokio::spawn(async move {
                loop {
                    let body = json!({"path": "a.txt", "patch": patch});
                    match call(&app, "/v1/edit", body).await {
                        (StatusCode::OK, _) => return,
                        (StatusCode::CONFLICT, body) => {
                            assert_eq!(body["code"], "destination_busy");
                        }
                        (status, body) => panic!("{status}: {body}"),
                    }
                    tokio::task::yield_now().await;
                }
            })
        });
        for edit in edits {
            edit.await.unwrap();
        }
        let content = std::fs::read_to_string(workspace.join("a.txt")).unwrap();
        assert!(content.contains("\nedited 1\n") && content.contains("\nedited 3998\n"));
    }
}

#[tokio::test]
async fn canceled_edit_is_finished_before_the_next_write() {
    let mut state = test_state();
    let (reached, mut edit_reached) = tokio::sync::mpsc::unbounded_channel();
    let (finish, may_finish) = std::sync::mpsc::channel::<()>();
    let may_finish = std::sync::Mutex::new(may_finish);
    state.workspace_budget = WorkspaceBudget::with_capacity_probe(
        &state.workspace_root,
        1024,
        std::sync::Arc::new(move |_: &Path| {
            let _ = reached.send(());
            // Fails for the later writes, because the sender is gone then.
            let _ = may_finish.lock().unwrap().recv();
            Ok(u64::MAX)
        }),
    )
    .unwrap();
    let workspace = workspace_with_old_file(&state);
    let app = app(state);
    let edit = {
        let app = app.clone();
        tokio::spawn(async move { replace(&app, "/v1/edit", "a.txt", None).await })
    };
    edit_reached.recv().await.unwrap();
    edit.abort();
    assert!(edit.await.unwrap_err().is_cancelled());

    let write = {
        let app = app.clone();
        tokio::spawn(async move {
            loop {
                let body = json!({"path": "a.txt", "content": "last\n"});
                match call(&app, "/v1/write", body).await {
                    (StatusCode::OK, _) => return,
                    (status, body) => assert_eq!(status, StatusCode::CONFLICT, "{body}"),
                }
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!write.is_finished());
    assert_eq!(
        std::fs::read(workspace.join("a.txt")).unwrap(),
        b"old\n",
        "the edit is still running"
    );
    drop(finish);
    timeout(Duration::from_secs(5), write)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(workspace.join("a.txt")).unwrap(), b"last\n");
    assert_eq!(names(&workspace), ["a.txt"]);
}

#[tokio::test]
async fn expected_sha256_detects_a_changed_or_missing_file() {
    for endpoint in ENDPOINTS {
        let state = test_state();
        let workspace = workspace_with_old_file(&state);
        let app = app(state);

        for (path, expected, code) in [
            ("a.txt", sha256("something else"), "content_changed"),
            ("missing", sha256("old\n"), "content_changed"),
            ("missing/missing", sha256("old\n"), "content_changed"),
            ("a.txt", "abc".to_string(), "invalid_argument"),
            ("a.txt", String::new(), "invalid_argument"),
        ] {
            let (_, body) = replace(&app, endpoint, path, Some(&expected)).await;
            assert_eq!(body["code"], code, "{endpoint} {path}: {body}");
            assert_eq!(std::fs::read(workspace.join("a.txt")).unwrap(), b"old\n");
            assert_eq!(names(&workspace), ["a.txt"], "{endpoint} {path}");
        }

        let expected = sha256("old\n").to_uppercase();
        let (status, body) = replace(&app, endpoint, "a.txt", Some(&expected)).await;
        assert_eq!(status, StatusCode::OK, "{endpoint}: {body}");
        let next = body["sha256"].as_str().unwrap();
        let (status, _) = write_bytes(&app, "a.txt", "newer\n", Some(next)).await;
        assert_eq!(status, StatusCode::OK, "{endpoint}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn replacement_keeps_the_permissions_of_the_old_file() {
    use crate::runtime_fetch_proxy::{CommandLifecycleLease, OutputCommitGuard};
    use std::os::unix::fs::PermissionsExt as _;

    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    let state = test_state();
    let workspace = workspace_with_old_file(&state);
    let file = workspace.join("a.txt");
    let default_mode = mode(&file);
    let app = app(state.clone());
    for (old, new) in [
        (0o755, 0o755),
        (0o775, 0o775),
        (0o600, 0o600),
        (0o444, 0o444),
        (0o2755, 0o755),
    ] {
        for endpoint in ENDPOINTS.into_iter().chain(["fetch"]) {
            std::fs::remove_file(&file).unwrap();
            std::fs::write(&file, b"old\n").unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(old)).unwrap();
            if endpoint == "fetch" {
                let mut output = OutputCommitGuard::new(
                    &state.workspace_root,
                    "ns",
                    "/workspace/a.txt",
                    &state.workspace_budget,
                    CommandLifecycleLease::default(),
                )
                .unwrap();
                output.write_chunk(b"new\n").unwrap();
                output.commit_if_active().unwrap();
            } else {
                let (status, body) = replace(&app, endpoint, "a.txt", None).await;
                assert_eq!(status, StatusCode::OK, "{endpoint} {old:o}: {body}");
            }
            assert_eq!(std::fs::read(&file).unwrap(), b"new\n");
            assert_eq!(mode(&file), new, "{endpoint} {old:o}");
        }
    }
    for endpoint in ["/v1/write", "/v1/write_bytes"] {
        let (status, _) = replace(&app, endpoint, "created", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(mode(&workspace.join("created")), default_mode);
        std::fs::remove_file(workspace.join("created")).unwrap();
    }
}

#[tokio::test]
async fn patch_with_unread_changes_is_rejected() {
    let state = test_state();
    let workspace = workspace_with_old_file(&state);
    let file = workspace.join("a.txt");
    let app = app(state);
    let first = "@@ -1,2 +1,2 @@\n-l1\n+L1\n l2\n";
    let second = "@@ -4,2 +4,2 @@\n l4\n-l5\n+L5\n";
    let one_changed = "L1\nl2\nl3\nl4\nl5\n";
    let both_changed = "L1\nl2\nl3\nl4\nL5\n";

    let accepted = [
        (first.to_string(), one_changed),
        (format!("{first}{second}"), both_changed),
        (
            format!(
                "Here is the patch:\n\n```diff\n--- a/a.txt\n+++ b/a.txt\n{first}{second}```\nDone.\n"
            ),
            both_changed,
        ),
        (
            format!(
                "Subject: x\n---\n a.txt | 2 +-\n\n--- a/a.txt\n+++ b/a.txt\n{first}-- \n2.50.0\n\n"
            ),
            one_changed,
        ),
        (
            "@@ -5 +5 @@\n-l5\n+L5\n\\ No newline at end of file\n".to_string(),
            "l1\nl2\nl3\nl4\nL5",
        ),
    ];
    for (patch, expected) in accepted {
        std::fs::write(&file, "l1\nl2\nl3\nl4\nl5\n").unwrap();
        let (status, body) = call(&app, "/v1/edit", json!({"path": "a.txt", "patch": patch})).await;
        assert_eq!(status, StatusCode::OK, "{patch}: {body}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), expected, "{patch}");
    }

    std::fs::write(&file, "l1\nl2\nl3\nl4\nl5\n").unwrap();
    for patch in [
        String::new(),
        "garbage".to_string(),
        "--- a/a.txt\n+++ b/a.txt\n".to_string(),
        "@@\n-l1\n+L1\n l2\n".to_string(),
        format!("{first}@@\n l4\n-l5\n+L5\n"),
        format!("@@\n-l1\n+L1\n l2\n{second}"),
        // The hunk also changes line 4, but the header counts only 3 lines.
        "@@ -1,3 +1,3 @@\n l1\n-l2\n+L2\n l3\n-l4\n+L4\n l5\n".to_string(),
        "@@ -1,6 +1,6 @@\n-l1\n+L1\n l2\n l3\n l4\n l5\n".to_string(),
    ] {
        let (status, body) = call(&app, "/v1/edit", json!({"path": "a.txt", "patch": patch})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{patch}: {body}");
        assert_eq!(body["code"], "invalid_patch", "{patch}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "l1\nl2\nl3\nl4\nl5\n",
            "{patch}"
        );
    }
}

#[tokio::test]
async fn file_names_can_have_255_bytes() {
    let state = test_state();
    let workspace = workspace_with_old_file(&state);
    let app = app(state);
    for name in [
        "n".repeat(219),
        "n".repeat(220),
        "n".repeat(255),
        "名".repeat(85),
    ] {
        for endpoint in ["/v1/write", "/v1/write_bytes", "/v1/edit"] {
            std::fs::write(workspace.join(&name), b"old\n").unwrap();
            let (status, body) = replace(&app, endpoint, &name, None).await;
            assert_eq!(status, StatusCode::OK, "{endpoint} {}: {body}", name.len());
            assert_eq!(std::fs::read(workspace.join(&name)).unwrap(), b"new\n");
        }
        std::fs::remove_file(workspace.join(&name)).unwrap();
    }
    assert_eq!(names(&workspace), ["a.txt"]);
}

#[cfg(unix)]
#[tokio::test]
async fn unusable_destination_is_named_in_the_error() {
    let state = test_state();
    let workspace = workspace_with_old_file(&state);
    std::fs::create_dir(workspace.join("directory")).unwrap();
    let app = app(state);
    let long = "n".repeat(256);
    for endpoint in ENDPOINTS {
        for (path, code, problem) in [
            ("directory", "wrong_file_type", "is a directory"),
            ("a.txt/x", "wrong_file_type", "\"a.txt\" is not a directory"),
            (&long, "name_too_long", "too long"),
            (&format!("{long}/x"), "name_too_long", "too long"),
        ] {
            let (status, body) = replace(&app, endpoint, path, None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{endpoint} {path}");
            assert_eq!(body["code"], code, "{endpoint} {path}");
            let message = body["error"].as_str().unwrap();
            assert!(message.contains(problem), "{endpoint} {path}: {message}");
        }
    }
}

#[tokio::test]
async fn linked_directory_is_rejected_without_looking_at_its_target() {
    for endpoint in ENDPOINTS {
        let state = test_state();
        let workspace = workspace_with_old_file(&state);
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("present"), b"old\n").unwrap();
        create_dir_symlink(outside.path(), &workspace.join("link")).unwrap();
        let app = app(state);

        let mut answers = Vec::new();
        for path in ["link/present", "link/missing"] {
            answers.push(replace(&app, endpoint, path, None).await);
        }
        assert_eq!(answers[0].0, StatusCode::FORBIDDEN, "{endpoint}");
        assert_eq!(answers[0], answers[1], "{endpoint}");
        assert_eq!(names(outside.path()), ["present"], "{endpoint}");
        assert_eq!(
            std::fs::read(outside.path().join("present")).unwrap(),
            b"old\n"
        );
    }
}

/// Such a directory cannot be opened to sync it, but the file has been replaced by then.
#[cfg(unix)]
#[tokio::test]
async fn file_in_a_directory_without_read_permission_is_replaced() {
    use std::os::unix::fs::PermissionsExt as _;

    for endpoint in ENDPOINTS {
        let state = test_state();
        let directory = test_workspace(&state, "ns").join("directory");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("a.txt"), b"old\n").unwrap();
        let set_mode = |mode| {
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set_mode(0o300);
        let (status, body) = replace(&app(state), endpoint, "directory/a.txt", None).await;
        set_mode(0o700);
        assert_eq!(status, StatusCode::OK, "{endpoint}: {body}");
        assert_eq!(std::fs::read(directory.join("a.txt")).unwrap(), b"new\n");
        assert_eq!(names(&directory), ["a.txt"], "{endpoint}");
    }
}

/// Reading a huge file can take minutes, and the namespace is in use as long.
#[cfg(unix)] // On Windows, the file would need the space on the disk.
#[tokio::test]
async fn canceled_write_does_not_read_the_old_content_to_the_end() {
    for endpoint in ["/v1/write", "/v1/write_bytes"] {
        let state = test_state();
        let path = workspace_with_old_file(&state).join("a.txt");
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_len(1 << 40).unwrap();
        let write = {
            let app = app(state.clone());
            tokio::spawn(
                async move { replace(&app, endpoint, "a.txt", Some(&sha256("old\n"))).await },
            )
        };
        let key = crate::identity::namespace_storage_key("ns");
        wait_until("the write starts", || {
            let change = state
                .workspace_budget
                .change_files(&key, &[&path], || Ok(0));
            change.is_err()
        })
        .await;
        write.abort();
        let end = timeout(Duration::from_secs(5), async {
            while state.namespace_gate.try_acquire_reset(&key).is_none() {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        });
        let has_ended = end.await.is_ok();
        // Otherwise the end of a failed test would wait for the thread that reads the file.
        file.set_len(0).unwrap();
        assert!(has_ended, "{endpoint}");
    }
}
