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

const TEST_ROLE: &str = "tidx_pool_test_role";

/// A cluster-wide role the tests switch to, dropped again by `drop_test_role`.
async fn create_test_role(pool: &Pool) {
    let c = pool.get().await.unwrap();
    c.batch_execute(&format!(
        "DO $$ BEGIN CREATE ROLE {TEST_ROLE} NOLOGIN; \
         EXCEPTION WHEN duplicate_object THEN NULL; END $$;"
    ))
    .await
    .unwrap();
}

/// Closes `pool` first: a pooled session still using the role would keep it.
async fn drop_test_role(pool: Pool) {
    pool.close();
    let admin = db::create_pool_with_size(&database_url(), 1).await.unwrap();
    let c = admin.get().await.unwrap();
    let _ = c
        .batch_execute(&format!("DROP ROLE IF EXISTS {TEST_ROLE}"))
        .await;
}

/// Leaves the session the way the attacker's committed query did.
async fn leave_session_state_behind(pool: &Pool) {
    create_test_role(pool).await;
    let c = pool.get().await.unwrap();
    c.batch_execute(&format!(
        "BEGIN; \
         SELECT set_config('tidx_test.marker', 'left-behind', false); \
         SELECT set_config('role', '{TEST_ROLE}', false); \
         COMMIT;"
    ))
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
    drop_test_role(pool).await;
    assert_eq!(current, TEST_ROLE);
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
    drop_test_role(pool).await;
    assert_eq!(current, session, "role reset");
    assert_eq!(marker, None, "settings reset");
}

// The public transaction is read-only, so it has nothing to commit. Rolling it
// back also undoes any session state a statement set, whatever pool it ran on
// (the CLI and embedded routers don't use the resetting pool).
#[tokio::test]
#[serial(db)]
async fn a_public_query_leaves_no_session_state_even_on_a_plain_pool() {
    let _db = TestDb::empty().await;
    let pool = db::create_pool_with_size(&database_url(), 1).await.unwrap();
    create_test_role(&pool).await;
    // db/app_role.sql revokes set_config from PUBLIC (engine_non_superuser_test
    // may have run it here); this test needs the leak it guards against.
    let set_config = "pg_catalog.set_config(text, text, boolean)";
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!("GRANT EXECUTE ON FUNCTION {set_config} TO tidx_query"))
        .await
        .unwrap();
    let ran = tidx::service::run_public_sql_postgres(
        &pool,
        &format!(
            "SELECT set_config('tidx_test.marker', 'left-behind', false) AS m, \
             set_config('role', '{TEST_ROLE}', false) AS r"
        ),
        5_000,
    )
    .await;
    let (current, session, marker) = next_session(&pool).await;
    pool.get()
        .await
        .unwrap()
        .batch_execute(&format!("REVOKE EXECUTE ON FUNCTION {set_config} FROM tidx_query"))
        .await
        .unwrap();
    drop_test_role(pool).await;
    ran.unwrap();
    assert_eq!(current, session, "role left behind");
    assert_eq!(marker, None, "setting left behind");
}

// /query used to share the engine's 48-connection pool; its own pool is
// smaller, so a caller who fills it must get an answer, not an endless wait.
#[tokio::test]
#[serial(db)]
async fn a_full_public_pool_answers_busy_within_the_time_limit() {
    let _db = TestDb::empty().await;
    let pool = db::create_public_query_pool(&database_url(), 1).await.unwrap();
    let held = pool.get().await.unwrap();
    let started = std::time::Instant::now();
    let err = tidx::service::run_public_sql_postgres(&pool, "SELECT 1 AS one", 300)
        .await
        .unwrap_err();
    assert!(err.is::<tidx::service::QueryPoolBusy>(), "{err:#}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    drop(held);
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
