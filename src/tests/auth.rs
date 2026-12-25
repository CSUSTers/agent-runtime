use super::*;

fn protected_app() -> Router {
    let mut state = test_state();
    state.auth = RuntimeAuth::Token(SecretString::new("secret"));
    app(state)
}

fn request(method: &str, path: &str, token: Option<&str>, body: Body) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    request.body(body).unwrap()
}

#[tokio::test]
async fn every_protected_endpoint_answers_401_without_reading_the_body() {
    let app = protected_app();
    let routes = crate::http::protected_routes();
    assert!(routes.len() >= 10);
    for (path, _) in routes {
        for token in [None, Some("wrong"), Some("")] {
            for method in ["GET", "POST"] {
                // This body never arrives.
                let body = Body::from_stream(futures_util::stream::pending::<
                    Result<bytes::Bytes, std::io::Error>,
                >());
                let response = timeout(
                    Duration::from_secs(5),
                    app.clone().oneshot(request(method, path, token, body)),
                )
                .await
                .unwrap_or_else(|_| panic!("{method} {path} waits for the body"))
                .unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::UNAUTHORIZED,
                    "{method} {path}"
                );
                assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
                assert_eq!(
                    error_body(response).await,
                    json!({"error": "unauthorized", "code": "unauthorized"})
                );
            }
        }
    }
}

#[tokio::test]
async fn token_is_checked_before_the_json_and_the_method_but_not_before_the_path() {
    let app = protected_app();
    for (method, path, token, status) in [
        ("POST", "/v1/read", None, StatusCode::UNAUTHORIZED),
        ("POST", "/v1/read", Some("secret"), StatusCode::BAD_REQUEST),
        ("GET", "/v1/read", None, StatusCode::UNAUTHORIZED),
        (
            "GET",
            "/v1/read",
            Some("secret"),
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        ("POST", "/v1/nope", None, StatusCode::NOT_FOUND),
        ("POST", "/v1/nope", Some("secret"), StatusCode::NOT_FOUND),
    ] {
        let response = app
            .clone()
            .oneshot(request(method, path, token, Body::from("{")))
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{method} {path} {token:?}");
    }
}
