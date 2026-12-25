use super::*;

async fn read_bytes(app: &Router, mut extra: serde_json::Value) -> axum::response::Response {
    let fields = extra.as_object_mut().unwrap();
    fields.entry("path").or_insert("file".into());
    let request = request_in_ns("/v1/read_bytes", extra);
    app.clone().oneshot(request).await.unwrap()
}

#[tokio::test]
async fn read_bytes_can_return_a_part_of_the_file() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("file"), b"0123456789").unwrap();
    std::fs::write(workspace.join("empty"), b"").unwrap();
    let app = app(state);
    for (request, size, expected) in [
        (json!({}), "10", "0123456789"),
        (json!({"offset": 7}), "10", "789"),
        (json!({"length": 3}), "10", "012"),
        (
            json!({"offset": 2, "length": 3, "max_bytes": 3}),
            "10",
            "234",
        ),
        (
            json!({"offset": 8, "length": 100, "max_bytes": 3}),
            "10",
            "89",
        ),
        (json!({"offset": 10}), "10", ""),
        (json!({"offset": 11, "length": 1}), "10", ""),
        (json!({"length": 0}), "10", ""),
        (json!({"path": "empty"}), "0", ""),
    ] {
        let response = read_bytes(&app, request.clone()).await;
        assert_eq!(response.status(), StatusCode::OK, "{request}");
        assert_eq!(response.headers()["x-runtime-file-size"], size, "{request}");
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH],
            expected.len().to_string(),
            "{request}"
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(body, expected, "{request}");
    }
}

#[tokio::test]
async fn read_bytes_names_the_limit_that_was_exceeded() {
    let mut state = test_state();
    state.read_bytes_max_bytes = 6;
    let workspace = test_workspace(&state, "ns");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("file"), b"0123456789").unwrap();
    let app = app(state);
    for (request, limit) in [
        (json!({}), "the limit of this runtime, 6"),
        (json!({"max_bytes": 100}), "the limit of this runtime, 6"),
        (json!({"max_bytes": 4}), "max_bytes 4"),
        (json!({"offset": 5, "max_bytes": 4}), "max_bytes 4"),
    ] {
        let response = read_bytes(&app, request.clone()).await;
        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "{request}"
        );
        let body = error_body(response).await;
        assert_eq!(body["code"], "file_too_large", "{request}");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains(limit), "{request}: {message}");
    }
    let response = read_bytes(&app, json!({"max_bytes": 100, "offset": 4})).await;
    assert_eq!(response.status(), StatusCode::OK);
}

async fn upload_with(
    app: &Router,
    uri: &str,
    headers: &[(&str, &[u8])],
) -> (StatusCode, serde_json::Value) {
    let mut request = Request::builder().method("POST").uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::from("content")).unwrap())
        .await
        .unwrap();
    (response.status(), error_body(response).await)
}

#[tokio::test]
async fn upload_parameters_can_have_any_language() {
    let app = app(test_state());
    let namespace = ("x-runtime-namespace", "项目-1".as_bytes());
    let run_id = ("x-runtime-run-id", "运行".as_bytes());
    let path = ("x-runtime-path", "/workspace/报告 1+1%20.pdf".as_bytes());
    let query = "/v1/write_bytes?namespace=%E9%A1%B9%E7%9B%AE-1&run_id=r";
    let query_path = "path=%2Fworkspace%2F%E6%8A%A5%E5%91%8A%201%2B1%2520.pdf";
    for (uri, headers) in [
        ("/v1/write_bytes", vec![namespace, run_id, path]),
        (&format!("{query}&{query_path}"), vec![]),
        (query, vec![path]),
    ] {
        let (status, body) = upload_with(&app, uri, &headers).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert_eq!(body["path"], "/workspace/报告 1+1%20.pdf", "{uri}");
        let read = json!({"namespace": "项目-1", "path": "报告 1+1%20.pdf"});
        let (_, body) = call(&app, "/v1/read", read).await;
        assert_eq!(body["content"], "content", "{uri}");
        let (status, _) = call(&app, "/v1/reset", json!({"namespace": "项目-1"})).await;
        assert_eq!(status, StatusCode::OK);
    }

    for (uri, headers) in [
        // Twice, missing, blank, and not UTF-8.
        (&format!("{query}&path=a"), vec![namespace]),
        (&format!("{query}&path=a&path=b"), vec![]),
        (&format!("{query}&path=a&max_bytes=0"), vec![]),
        (&query.to_string(), vec![]),
        (&format!("{query}&path=%20"), vec![]),
        (&format!("{query}&path=%FF"), vec![]),
        (
            &query.to_string(),
            vec![("x-runtime-path", b"\xd6\xd0".as_slice())],
        ),
    ] {
        let (status, body) = upload_with(&app, uri, &headers).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_eq!(body["code"], "invalid_argument", "{uri}: {body}");
    }
}

#[tokio::test]
async fn unknown_upload_header_is_refused_but_not_an_unknown_query_parameter() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let uri = "/v1/write_bytes?namespace=ns&run_id=run&path=a.txt&utm_source=x&trace=1";
    // The name of the parameter is spelled like in the query.
    for name in ["x-runtime-foo", "x-runtime-max_bytes"] {
        let (status, body) = upload_with(&app, uri, &[(name, b"my-secret")]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_argument");
        assert_eq!(body["error"], format!("unknown header {name}"));
        assert!(!workspace.exists());
    }
    let (status, body) = upload_with(&app, uri, &[("x-request-id", b"1")]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// Sends one chunk and then nothing.
fn stalled_body() -> Body {
    let first = futures_util::stream::iter([Ok::<_, std::io::Error>("first")]);
    Body::from_stream(futures_util::StreamExt::chain(
        first,
        futures_util::stream::pending(),
    ))
}

async fn assert_nothing_is_left(app: &Router, workspace: &Path) {
    assert_eq!(std::fs::read_dir(workspace).unwrap().count(), 0);
    assert_eq!(call(app, "/v1/reset", json!({})).await.0, StatusCode::OK);
}

#[tokio::test]
async fn stalled_upload_ends_after_the_idle_timeout() {
    let mut state = test_state();
    state.transfer_idle_timeout = Duration::from_millis(300);
    let workspace = test_workspace(&state, "ns");
    let app = app(state);
    let request = upload("ns", "file", stalled_body());
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(error_body(response).await["code"], "body_timeout");
    assert_nothing_is_left(&app, &workspace).await;

    // Longer than the timeout in total, but never without data for so long.
    let slow = futures_util::stream::unfold(0, |chunk| async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        (chunk < 15).then_some((Ok::<_, std::io::Error>("x"), chunk + 1))
    });
    let request = upload("ns", "file", Body::from_stream(slow));
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(std::fs::read(workspace.join("file")).unwrap().len(), 15);
}

#[tokio::test]
async fn shutdown_aborts_a_stalled_upload() {
    let state = test_state();
    let workspace = test_workspace(&state, "ns");
    let shutdown = state.shutdown.clone();
    let app = app(state);
    let request = upload("ns", "file", stalled_body());
    let upload = tokio::spawn(app.clone().oneshot(request));
    wait_until("the upload starts", || {
        std::fs::read_dir(&workspace).map_or(0, Iterator::count) > 0
    })
    .await;
    shutdown.cancel();
    let response = timeout(Duration::from_secs(5), upload)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(error_body(response).await["code"], "body_incomplete");
    assert_nothing_is_left(&app, &workspace).await;
}
