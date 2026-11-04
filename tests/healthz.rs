use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use garmr::{AppState, build_app, identity::ConfigKeyStore};
use tower::ServiceExt;

#[tokio::test]
async fn healthz_returns_200_without_a_key() {
    let app = build_app(AppState::new(Arc::new(ConfigKeyStore::new(&[]))));

    let response = app
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
}
