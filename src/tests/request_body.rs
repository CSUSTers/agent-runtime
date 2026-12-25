use super::*;
use futures_util::{StreamExt as _, stream};

async fn post(
    app: &Router,
    path: &str,
    content_type: &str,
    body: impl Into<Body>,
) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", content_type)
        .body(body.into())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    (response.status(), error_body(response).await)
}

const JSON_ENDPOINTS: [&str; 7] = [
    "/v1/read",
    "/v1/read_bytes",
    "/v1/grep",
    "/v1/write",
    "/v1/edit",
    "/v1/bash",
    "/v1/reset",
];

#[tokio::test]
async fn rejected_bodies_have_the_same_error_on_every_endpoint() {
    let app = app(test_state());
    let too_large = format!(r#"{{"namespace": "{}"}}"#, "x".repeat(3 * 1024 * 1024));
    let cases = [
        ("text/plain", "{}", ErrorCode::UnsupportedMediaType),
        ("application/json", "{", ErrorCode::InvalidJson),
        ("application/json", "{} {}", ErrorCode::InvalidBody),
        ("application/json", "[1]", ErrorCode::InvalidBody),
        ("application/json", &too_large, ErrorCode::BodyTooLarge),
    ];
    for path in JSON_ENDPOINTS {
        for (content_type, body, code) in cases {
            let (status, answer) = post(&app, path, content_type, body.to_string()).await;
            assert_eq!(answer["code"], code.as_str(), "{path}: {answer}");
            assert_eq!(status, code.status(), "{path}: {answer}");
            assert!(answer["error"].is_string(), "{path}: {answer}");
        }
    }
}

#[tokio::test]
async fn body_errors_name_the_field_but_not_its_value() {
    let app = app(test_state());
    for (path, extra, field) in [
        ("/v1/read", json!({}), "path"),
        ("/v1/read", json!({"path": ["my-secret"]}), "path"),
        ("/v1/bash", json!({}), "command"),
        (
            "/v1/bash",
            json!({"command": "true", "timeout": 5}),
            "timeout",
        ),
        (
            "/v1/bash",
            json!({"command": "true", "fetch_credentials": {"my-secret": 5}}),
            "fetch_credentials",
        ),
        (
            "/v1/read_bytes",
            json!({"path": "x", "max_bytes": "my-secret, expected"}),
            "max_bytes",
        ),
        ("/v1/reset", json!({"namespace": 5}), "namespace"),
        ("/v1/reset", json!({"run_id": {"my-secret": 1}}), "run_id"),
        ("/v1/reset", json!({"cwd": ["my-secret"]}), "cwd"),
    ] {
        let (status, answer) = call(&app, path, extra.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{extra}: {answer}"
        );
        assert_eq!(answer["code"], "invalid_body", "{extra}: {answer}");
        let message = answer["error"].as_str().unwrap();
        assert!(
            message.contains(&format!("`{field}`")),
            "{extra}: {message}"
        );
        assert!(!message.contains("my-secret"), "{extra}: {message}");
    }

    let (_, answer) = post(
        &app,
        "/v1/reset",
        "application/json",
        r#"{"run_id": "run"}"#,
    )
    .await;
    assert_eq!(answer["error"], "missing field `namespace`");
}

#[tokio::test]
async fn problems_in_the_environment_fields_keep_their_own_code() {
    let app = app(test_state());
    for extra in [
        json!({"bash_env_version": "my-secret"}),
        json!({"bash_env_version": -1}),
        json!({"env": {"KEY": ["my-secret"]}}),
        json!({"env": "my-secret"}),
        json!({"skill_env": [{"source": "my-secret", "name": "demo"}]}),
        json!({"skill_env": "my-secret"}),
    ] {
        let mut body = extra.clone();
        body["command"] = json!("true");
        let (status, answer) = call(&app, "/v1/bash", body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{extra}");
        assert_eq!(
            answer,
            json!({
                "error": "runtime_env_request",
                "code": "runtime_env_request",
                "retryable": false,
            }),
            "{extra}"
        );
    }
}

#[tokio::test]
async fn json_limit_is_exact_and_does_not_apply_to_uploads() {
    let mut state = test_state();
    state.max_json_body_bytes = 1000;
    let app = app(state);
    let write = |length: usize| {
        let empty = json!({"namespace": "ns", "run_id": "run", "path": "a.txt", "content": ""});
        let padding = length - empty.to_string().len();
        let mut body = empty;
        body["content"] = json!("x".repeat(padding));
        body.to_string()
    };
    let (status, _) = post(&app, "/v1/write", "application/json", write(1000)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, answer) = post(&app, "/v1/write", "application/json", write(1001)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let message = answer["error"].as_str().unwrap();
    assert!(message.contains("1000 bytes") && message.contains("/v1/write_bytes"));

    let upload = upload("ns", "upload.bin", Body::from(vec![0; 5000]));
    let response = app.oneshot(upload).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn bodies_with_very_many_values_are_refused() {
    let app = app(test_state());
    let list = json!({"exclude": vec![""; 10_000]});
    let (status, answer) = call(&app, "/v1/list", list).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(answer["error"], "more than 10000 values in one request");

    // They are only a text here.
    let write = json!({"path": "a.txt", "content": "\\\"[{,".repeat(10_000)});
    let (_, answer) = call(&app, "/v1/write", write).await;
    assert_eq!(answer["bytes"], 50_000, "{answer}");
}

#[tokio::test(start_paused = true)]
async fn json_body_can_be_slow_but_not_stop() {
    let state = test_state();
    let idle_timeout = state.transfer_idle_timeout;
    let app = app(state);
    let write = json!({"namespace": "ns", "run_id": "run", "path": "a.txt", "content": "text"});
    let parts = write
        .to_string()
        .into_bytes()
        .chunks(10)
        .map(<[u8]>::to_vec)
        .collect::<Vec<_>>();
    let answer_to = async |body| {
        // More than all pauses together.
        let limit = idle_timeout * 20;
        timeout(limit, post(&app, "/v1/write", "application/json", body))
            .await
            .expect("a body that stops must not keep the request open")
    };

    let first = stream::iter([Ok::<_, std::io::Error>(parts[0].clone())]);
    let stopped = Body::from_stream(first.chain(stream::pending()));
    let start = tokio::time::Instant::now();
    let (status, answer) = answer_to(stopped).await;
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{answer}");
    assert_eq!(answer["code"], "body_timeout");
    assert_eq!(start.elapsed(), idle_timeout);

    let slow = Body::from_stream(stream::iter(parts).then(move |part| async move {
        tokio::time::sleep(idle_timeout - Duration::from_secs(1)).await;
        Ok::<_, std::io::Error>(part)
    }));
    let (status, answer) = answer_to(slow).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
}
