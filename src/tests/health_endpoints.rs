use super::*;

async fn get(app: &Router, path: &str) -> (StatusCode, serde_json::Value) {
    let response = app.clone().oneshot(get_request(path)).await.unwrap();
    (response.status(), error_body(response).await)
}

#[tokio::test]
async fn health_and_readiness_need_no_token_and_tell_no_reason() {
    let mut state = test_state();
    state.auth = RuntimeAuth::Token(SecretString::new("secret"));
    let health = state.bash_health.clone();
    let app = app(state);
    let ok = (StatusCode::OK, json!({"ok": true}));

    assert_eq!(get(&app, "/healthz").await, ok);
    assert_eq!(
        get(&app, "/readyz?x=1").await,
        (StatusCode::OK, json!({"ready": true}))
    );

    health.latch_enforcement_failure("test");
    assert_eq!(get(&app, "/healthz").await, ok);
    assert_eq!(
        get(&app, "/readyz").await,
        (StatusCode::SERVICE_UNAVAILABLE, json!({"ready": false}))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn readiness_probes_a_required_broker_only_once_for_many_requests() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let mut state = test_state();
    state.require_fetch_for_readiness = true;
    let broker = tokio::net::UnixListener::bind(state.fetch_proxy.socket_path().unwrap()).unwrap();
    let probes = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&probes);
    tokio::spawn(async move {
        while let Ok((stream, _)) = broker.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    let app = app(state);

    let requests = (0..100).map(|_| get(&app, "/readyz"));
    for (status, _) in futures_util::future::join_all(requests).await {
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
    assert_eq!(probes.load(Ordering::SeqCst), 1);
}
