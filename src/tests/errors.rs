use super::*;

#[test]
fn every_error_code_has_its_own_name() {
    let names = ErrorCode::ALL
        .iter()
        .map(|code| code.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(names.len(), ErrorCode::ALL.len());
}

#[cfg(unix)]
#[tokio::test]
async fn file_errors_have_a_code_for_every_cause() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let mut state = test_state();
    state.workspace_budget = WorkspaceBudget::new(&state.workspace_root, 1024).unwrap();
    let workspace = test_workspace(&state, "ns");
    std::fs::create_dir_all(workspace.join("dir")).unwrap();
    std::fs::write(workspace.join("a.txt"), b"one\n").unwrap();
    std::fs::write(workspace.join("binary"), b"\xff\xfe").unwrap();
    symlink("a.txt", workspace.join("link")).unwrap();
    symlink("dir", workspace.join("dirlink")).unwrap();
    let _socket = std::os::unix::net::UnixListener::bind(workspace.join("socket")).unwrap();
    let root = rustix::process::geteuid().is_root();
    std::fs::write(workspace.join("locked"), b"secret").unwrap();
    std::fs::set_permissions(
        workspace.join("locked"),
        std::fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    let app = app(state);
    let long_name = "n".repeat(300);

    let mut cases = Vec::new();
    for endpoint in ["/v1/read", "/v1/read_bytes", "/v1/write", "/v1/edit"] {
        for (path, code) in [
            ("missing/../a.txt", ErrorCode::PathNotAllowed),
            ("/etc/passwd", ErrorCode::PathNotAllowed),
            ("link", ErrorCode::PathNotAllowed),
            ("dirlink/x", ErrorCode::PathNotAllowed),
            ("dir", ErrorCode::WrongFileType),
            ("socket", ErrorCode::WrongFileType),
            ("a.txt/x", ErrorCode::WrongFileType),
            (&long_name, ErrorCode::NameTooLong),
            ("nul\0byte", ErrorCode::InvalidArgument),
        ] {
            cases.push((endpoint, json!({"path": path}), code));
        }
    }
    for endpoint in ["/v1/read", "/v1/read_bytes", "/v1/edit"] {
        cases.push((
            endpoint,
            json!({"path": "missing"}),
            ErrorCode::PathNotFound,
        ));
        if !root {
            cases.push((
                endpoint,
                json!({"path": "locked"}),
                ErrorCode::PermissionDenied,
            ));
        }
    }
    cases.extend([
        ("/v1/read", json!({"path": "binary"}), ErrorCode::NotUtf8),
        ("/v1/edit", json!({"path": "binary"}), ErrorCode::NotUtf8),
        (
            "/v1/read_bytes",
            json!({"path": "a.txt", "max_bytes": 1}),
            ErrorCode::FileTooLarge,
        ),
        (
            "/v1/edit",
            json!({"path": "a.txt", "patch": "@@ nonsense"}),
            ErrorCode::InvalidPatch,
        ),
        (
            "/v1/edit",
            json!({"path": "a.txt", "patch": "@@ -1 +1 @@\n-other\n+two\n"}),
            ErrorCode::PatchConflict,
        ),
        (
            "/v1/grep",
            json!({"pattern": "\\w{5000}"}),
            ErrorCode::InvalidPattern,
        ),
        (
            "/v1/write",
            json!({"path": "big", "content": "x".repeat(2000)}),
            ErrorCode::QuotaExceeded,
        ),
        (
            "/v1/bash",
            json!({"command": " "}),
            ErrorCode::InvalidArgument,
        ),
    ]);

    for (endpoint, mut extra, code) in cases {
        let defaults = match endpoint {
            "/v1/write" => json!({"content": "text"}),
            "/v1/edit" => json!({"patch": "@@ -1 +1 @@\n-one\n+two\n"}),
            _ => json!({}),
        };
        for (name, value) in defaults.as_object().unwrap() {
            extra
                .as_object_mut()
                .unwrap()
                .entry(name)
                .or_insert(value.clone());
        }
        let (status, body) = call(&app, endpoint, extra.clone()).await;
        assert_eq!(body["code"], code.as_str(), "{endpoint} {extra}: {body}");
        assert_eq!(status, code.status(), "{endpoint} {extra}");
        let message = body["error"].as_str().unwrap();
        if code != ErrorCode::QuotaExceeded {
            assert!(
                !message.contains("budget") && !message.contains("capacity"),
                "{endpoint} {extra}: {message}"
            );
        }
    }
    assert_eq!(std::fs::read(workspace.join("a.txt")).unwrap(), b"one\n");
}

#[tokio::test]
async fn unknown_routes_and_methods_have_a_body() {
    let app = app(test_state());
    let response = app.clone().oneshot(get_request("/v1/nope")).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(error_body(response).await["code"], "route_not_found");
    let response = app.oneshot(get_request("/v1/read")).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[header::ALLOW], "POST");
    assert_eq!(error_body(response).await["code"], "method_not_allowed");
}

#[tokio::test]
async fn full_disk_is_not_reported_as_an_exceeded_quota() {
    let mut state = test_state();
    state.workspace_budget = WorkspaceBudget::with_capacity_probe(
        &state.workspace_root,
        1024,
        std::sync::Arc::new(|_: &Path| Ok(3)),
    )
    .unwrap();
    let app = app(state);
    let (status, body) = call(
        &app,
        "/v1/write",
        json!({"path": "a.txt", "content": "text"}),
    )
    .await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(body["code"], "disk_full");
}

#[tokio::test]
async fn second_writer_of_a_file_is_told_to_retry() {
    let app = app(test_state());
    let (first, finish) = stalled_upload(&app, "ns", "a.txt", 10).await;

    let write = json!({"path": "a.txt", "content": "text"});
    for (path, body, code, retry_after) in [
        ("/v1/write", write.clone(), "destination_busy", Some("1")),
        ("/v1/reset", json!({}), "namespace_active", None),
    ] {
        let request = request_in_ns(path, body);
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let header = response.headers().get(header::RETRY_AFTER);
        assert_eq!(header.map(|value| value.to_str().unwrap()), retry_after);
        let body = error_body(response).await;
        assert_eq!(body["code"], code);
        assert_eq!(body["retryable"], retry_after.is_some());
    }

    drop(finish);
    assert_eq!(first.await.unwrap(), StatusCode::OK);
    assert_eq!(call(&app, "/v1/write", write).await.0, StatusCode::OK);
}

#[tokio::test]
async fn interrupted_upload_is_body_incomplete() {
    let app = app(test_state());
    let body = Body::from_stream(futures_util::stream::iter([
        Ok("part"),
        Err(std::io::Error::other("connection reset")),
    ]));
    let response = app.oneshot(upload("ns", "a.txt", body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error_body(response).await["code"], "body_incomplete");
}

#[tokio::test]
async fn unavailable_bash_tells_details_only_to_the_operator() {
    let mut state = test_state();
    state.command_supervisor = None;
    state.bash_health = BashHealth::unavailable(
        "bash unavailable: runtime cgroup topology is invalid",
        "/sys/fs/cgroup/secret/cpu.max must be 200000 100000",
    );
    let app = app(state);
    let (status, body) = call(&app, "/v1/bash", json!({"command": "true"})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        json!({
            "error": "bash unavailable: runtime cgroup topology is invalid",
            "code": "bash_unavailable",
            "retryable": true,
        })
    );
    let response = app.oneshot(get_request("/v1/status")).await.unwrap();
    assert_eq!(
        error_body(response).await["readiness_error"],
        "bash unavailable: runtime cgroup topology is invalid: \
         /sys/fs/cgroup/secret/cpu.max must be 200000 100000"
    );
}
