use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use heterion_router_db::Db;
use heterion_router_gateway::{AppState, backend::EchoBackend, build_router_with_state};
use http_body_util::BodyExt;
use serde_json::Value;
use tower::ServiceExt;

#[tokio::test]
async fn intelligence_reload_publishes_offline_import_without_restarting() {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    let router = build_router_with_state(AppState::with_db(Arc::new(EchoBackend), db.clone()));
    let request = |method: &str, path: &str| {
        router.clone().oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
    };
    db.connection()
        .execute_batch(
            r#"
        INSERT INTO model_intelligence(provider,model_id,dimension,score,as_of,source,source_url)
        VALUES ('test','m','general',NULL,date('now'),'fixture','https://example.test/benchmark');
    "#,
        )
        .unwrap();
    let response = request("GET", "/api/intelligence/models").await.unwrap();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let result: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(result["models"].as_array().unwrap().len(), 0);
    let reload = request("POST", "/api/intelligence/reload").await.unwrap();
    assert_eq!(reload.status(), StatusCode::OK);
    let response = request("GET", "/api/intelligence/models").await.unwrap();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let result: Value = serde_json::from_slice(&body).unwrap();
    let row = &result["models"][0];
    assert_eq!(row["provider"], "test");
    assert_eq!(row["source_url"], "https://example.test/benchmark");
    assert!(row["score"].is_null());
    assert_eq!(row["freshness"], "unknown");
}

#[tokio::test]
async fn usage_series_is_manage_only_and_validates_the_query() {
    let db = Arc::new(Db::open_in_memory().unwrap());
    db.migrate().unwrap();
    db.connection().execute_batch(r#"
        INSERT INTO api_keys (id, name, key, scopes, created_at) VALUES ('op','operator','fixture-operator','["manage"]', datetime('now'));
        INSERT INTO api_keys (id, name, key, scopes, created_at) VALUES ('read','reader','fixture-reader','["self:usage"]', datetime('now'));
        INSERT INTO usage_history(provider,model,api_key_id,success,tokens_input,tokens_input_provenance,timestamp)
            VALUES ('p','m+x/å','do-not-export',1,0,'reported',datetime('now','-1 hour'));
        INSERT INTO usage_history(provider,model,success,timestamp)
            VALUES ('p','m+x/å',0,datetime('now','-1 hour'));
        INSERT INTO usage_history(provider,model,success,timestamp)
            VALUES ('p','different',1,datetime('now','-2 hours'));
    "#).unwrap();
    let router = build_router_with_state(AppState::with_db(Arc::new(EchoBackend), db));
    let get = |uri: &str, credential: Option<&str>| {
        let mut req = Request::builder().uri(uri);
        if let Some(credential) = credential {
            req = req.header("authorization", format!("Bearer {credential}"));
        }
        router.clone().oneshot(req.body(Body::empty()).unwrap())
    };
    let query = "/api/usage/series?days=1&provider=p&model=m%2Bx%2F%C3%A5";
    assert_eq!(
        get(query, None).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        get(query, Some("fixture-reader")).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    for query in [
        "days=2",
        "days=1&days=7",
        "days=1&model=",
        "days=1&provider=%0A",
        "days=1&unexpected=1",
    ] {
        let uri = format!("/api/usage/series?{query}");
        assert_eq!(
            get(&uri, Some("fixture-operator")).await.unwrap().status(),
            StatusCode::BAD_REQUEST,
            "{uri}"
        );
    }
    let response = get(query, Some("fixture-operator")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let result: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(result["bucket"], 3600);
    assert_eq!(result["points"].as_array().unwrap().len(), 24);
    assert_eq!(result["totals"]["requests"], 2);
    assert_eq!(result["totals"]["failures"], 1);
    assert_eq!(result["totals"]["input_tokens"], 0);
    assert!(result["totals"]["output_tokens"].is_null());
    assert_eq!(
        result["totals"]["coverage"]["input_tokens"]["historical"],
        1
    );
    assert_eq!(result["totals"]["coverage"]["input_tokens"]["reported"], 1);
    assert!(!String::from_utf8_lossy(&body).contains("do-not-export"));
}
