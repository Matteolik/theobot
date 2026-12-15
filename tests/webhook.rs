mod common;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use std::sync::Arc;
use tempfile::tempdir;
use theobot::{
    config::Mode,
    db::Db,
    webhook::{router, WebhookState, MAX_BODY},
};
use tower::ServiceExt;

#[tokio::test]
async fn authenticated_bounded_idempotent_webhook() {
    let d = tempdir().unwrap();
    let cfg = common::config(d.path(), Mode::Live);
    let db = Arc::new(Db::open(&d.path().join("db")).unwrap());
    let state = WebhookState {
        cfg: cfg.clone(),
        db: db.clone(),
        engine: Arc::new(common::Fake::default()),
    };
    let app = router(state.clone());
    let secret = "Bearer test-secret-of-at-least-32-characters";
    let payload=serde_json::json!({"status":"update","image":"nginx:latest","digest":format!("sha256:{}","a".repeat(64)),"metadata":{"ctn_id":"known"}}).to_string();
    let send = |auth: &str, body: String, path: &str| {
        Request::builder()
            .method("POST")
            .uri(path)
            .header("Authorization", auth)
            .body(Body::from(body))
            .unwrap()
    };
    assert_eq!(
        app.clone()
            .oneshot(send("Bearer wrong", payload.clone(), "/diun"))
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.clone()
            .oneshot(send(secret, "x".repeat(MAX_BODY + 1), "/diun"))
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        app.clone()
            .oneshot(send(secret, "bad".into(), "/diun"))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.clone()
            .oneshot(send(secret, payload.clone(), "/other"))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    for _ in 0..2 {
        assert_eq!(
            app.clone()
                .oneshot(send(secret, payload.clone(), "/diun"))
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        )
    }
    assert_eq!(
        theobot::webhook::resolve_pending_once(&state)
            .await
            .unwrap(),
        1
    );
    assert_eq!(db.dispatch_due(&cfg.policies, Mode::Live, 600).unwrap(), 1);
    assert!(db.claim().unwrap().is_none());
    assert!(db
        .outbox_next()
        .unwrap()
        .unwrap()
        .1
        .text
        .contains("homepage"));
}

#[tokio::test]
async fn accepted_webhook_survives_docker_outage_and_restart() {
    let d = tempdir().unwrap();
    let cfg = common::config(d.path(), Mode::Live);
    let path = d.path().join("db");
    let fake = Arc::new(common::Fake::default());
    fake.fail_at(&["resolve"]);
    let db = Arc::new(Db::open(&path).unwrap());
    let state = WebhookState {
        cfg: cfg.clone(),
        db: db.clone(),
        engine: fake.clone(),
    };
    let app = router(state.clone());
    let payload=serde_json::json!({"status":"update","image":"nginx:latest","digest":format!("sha256:{}","b".repeat(64)),"metadata":{"ctn_id":"known","ctn_command":"never persist this"}}).to_string();
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/diun")
                .header(
                    "Authorization",
                    "Bearer test-secret-of-at-least-32-characters",
                )
                .body(Body::from(payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(!fake.called("resolve"));
    assert_eq!(
        theobot::webhook::resolve_pending_once(&state)
            .await
            .unwrap(),
        0
    );
    assert!(fake.called("resolve"));
    drop(state);
    drop(db);
    let conn = rusqlite::Connection::open(&path).unwrap();
    let persisted: String = conn
        .query_row("SELECT payload FROM diun_inbox", [], |r| r.get(0))
        .unwrap();
    assert!(!persisted.contains("never persist this"));
    // Move the persisted retry deadline forward in the fixture, avoiding a
    // real 15-second sleep in the test suite.
    conn.execute("UPDATE diun_inbox SET next_attempt=0", [])
        .unwrap();
    drop(conn);
    fake.fail_at(&[]);
    let db = Arc::new(Db::open(&path).unwrap());
    let state = WebhookState {
        cfg: cfg.clone(),
        db: db.clone(),
        engine: fake,
    };
    assert_eq!(
        theobot::webhook::resolve_pending_once(&state)
            .await
            .unwrap(),
        1
    );
    assert_eq!(db.dispatch_due(&cfg.policies, Mode::Live, 600).unwrap(), 1);
    assert!(db.claim().unwrap().is_none());
    assert!(db
        .outbox_next()
        .unwrap()
        .unwrap()
        .1
        .text
        .contains("homepage"));
}
