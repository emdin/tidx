//! 2026-11-30 incident: a public /query statement ran
//! `set_config('role', 'tidx_query', false)` and committed. That pooled
//! connection stayed `tidx_query`; the sync engine drew it from the same pool,
//! and every write on it failed ("permission denied for table sync_state").
//!
//! Public SQL now runs on its own pool, which resets each connection before
//! reuse, so session state a query leaves behind can't reach the engine or the
//! next caller.

mod common;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
use axum::http::{Request, StatusCode};
use common::testdb::TestDb;
use serial_test::serial;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tidx::api;
use tidx::broadcast::Broadcaster;
use tidx::db::{self, Pool};
use tokio::sync::RwLock;
use tower::Service;

fn database_url() -> String {
    std::env::var("DATABASE_URL").expect("DATABASE_URL must be set")
}

/// Leaves the session the way the attacker's committed query did.
async fn leave_session_state_behind(pool: &Pool) {
    let c = pool.get().await.unwrap();
    c.batch_execute(
        "DO $$ BEGIN CREATE ROLE tidx_pool_test_role NOLOGIN; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$; \
         BEGIN; \
         SELECT set_config('tidx_test.marker', 'left-behind', false); \
         SELECT set_config('role', 'tidx_pool_test_role', false); \
         COMMIT;",
    )
    .await
    .unwrap();
}

/// `(current_user, session_user, tidx_test.marker)` on the next connection.
async fn next_session(pool: &Pool) -> (String, String, Option<String>) {
    let c = pool.get().await.unwrap();
    let r = c
        .query_one(
            "SELECT current_user::text, session_user::text, \
             nullif(current_setting('tidx_test.marker', true), '')",
            &[],
        )
        .await
        .unwrap();
    (r.get(0), r.get(1), r.get(2))
}

#[tokio::test]
#[serial(db)]
async fn a_shared_pool_hands_on_whatever_state_the_last_query_left() {
    let pool = db::create_pool_with_size(&database_url(), 1).await.unwrap();
    leave_session_state_behind(&pool).await;
    let (current, _, marker) = next_session(&pool).await;
    assert_eq!(current, "tidx_pool_test_role");
    assert_eq!(marker.as_deref(), Some("left-behind"));
}

#[tokio::test]
#[serial(db)]
async fn the_public_query_pool_resets_each_connection_before_reuse() {
    let pool = db::create_public_query_pool(&database_url(), 1)
        .await
        .unwrap();
    leave_session_state_behind(&pool).await;
    let (current, session, marker) = next_session(&pool).await;
    assert_eq!(current, session, "role reset");
    assert_eq!(marker, None, "settings reset");
}

#[tokio::test]
#[serial(db)]
async fn query_runs_on_the_public_query_pool() {
    let _db = TestDb::empty().await;
    let query_pool = db::create_public_query_pool(&database_url(), 2)
        .await
        .unwrap();
    // The engine/API pool map is empty: if /query drew from it, chain 1 would
    // be unknown.
    let mut svc: IntoMakeServiceWithConnectInfo<Router, SocketAddr> = api::router_shared(
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(RwLock::new(HashMap::from([(1u64, query_pool)]))),
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(RwLock::new(HashMap::new())),
        1,
        Arc::new(Broadcaster::new()),
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(RwLock::new(HashMap::new())),
        &tidx::config::HttpConfig::default(),
    )
    .into_make_service_with_connect_info::<SocketAddr>();
    let mut app = svc
        .call(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();

    let resp = app
        .call(
            Request::builder()
                .uri("/query?chainId=1&sql=SELECT%201%20AS%20one")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap(),
    )
    .unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rows"][0][0], 1, "{body}");
}
