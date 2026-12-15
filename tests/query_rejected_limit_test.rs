//! Per-client allowance for `/query` requests the SQL filter refuses.
//!
//! 2026-12-14/15: two addresses sent about 1,050 refused queries to map which
//! functions and comment tricks the filter lets through, at 13-26 requests a
//! minute: under the request limit, and under what real clients send (up to
//! 87 a minute). Refused queries are what set them apart (other outside
//! callers had at most 3 in a week), so those get an allowance of their own.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
use axum::http::{Request, StatusCode};
use tower::Service;

use tidx::api;
use tidx::broadcast::Broadcaster;
use tidx::config::HttpConfig;
use tidx::db::Pool;

const CADDY: &str = "172.18.0.4:40000";
const PROBER: &str = "203.0.113.7";
const REFUSED: &str = "SELECT pg_read_file('/etc/passwd')";
const PASSES: &str = "SELECT 1";

fn config(per_hour: u32, burst: u32, exempt: &[&str]) -> HttpConfig {
    HttpConfig {
        trusted_cidrs: vec!["172.16.0.0/12".to_string()],
        query_rejected_limit_per_hour: per_hour,
        query_rejected_limit_burst: burst,
        query_rate_limit_exempt: exempt.iter().map(|s| s.to_string()).collect(),
        ..HttpConfig::default()
    }
}

/// A pool whose database does not exist. The filter runs before any
/// connection is made, so a refused query never touches it, and a query that
/// passes the filter fails at the database: the kind of failure that must not
/// count.
fn unreachable_pool() -> Pool {
    let mut cfg = deadpool_postgres::Config::new();
    cfg.host = Some("127.0.0.1".to_string());
    cfg.port = Some(1);
    cfg.user = Some("nobody".to_string());
    cfg.dbname = Some("none".to_string());
    cfg.create_pool(Some(deadpool_postgres::Runtime::Tokio1), tokio_postgres::NoTls)
        .unwrap()
}

type Svc = <IntoMakeServiceWithConnectInfo<Router, SocketAddr> as Service<SocketAddr>>::Response;

async fn service(config: &HttpConfig) -> Svc {
    service_for_peer(config, CADDY).await
}

async fn service_for_peer(config: &HttpConfig, peer: &str) -> Svc {
    let router = api::router_with_options(
        HashMap::from([(1, unreachable_pool())]),
        HashMap::new(),
        HashMap::new(),
        1,
        Arc::new(Broadcaster::new()),
        HashMap::new(),
        config,
    );
    let mut svc = router.into_make_service_with_connect_info::<SocketAddr>();
    svc.call(peer.parse::<SocketAddr>().unwrap()).await.unwrap()
}

fn get(client: &str, sql: &str, extra: &str) -> Request<Body> {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("chainId", "1")
        .append_pair("sql", sql)
        .finish();
    Request::builder()
        .uri(format!("/query?{query}{extra}"))
        .header("x-forwarded-for", client)
        .body(Body::empty())
        .unwrap()
}

fn post(client: &str, sql: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/query")
        .header("content-type", "application/json")
        .header("x-forwarded-for", client)
        .body(Body::from(
            serde_json::json!({ "chainId": 1, "sql": sql }).to_string(),
        ))
        .unwrap()
}

struct Answer {
    status: StatusCode,
    retry_after: Option<u64>,
    body: String,
}

async fn send(svc: &mut Svc, request: Request<Body>) -> Answer {
    let resp = svc.call(request).await.unwrap();
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().parse().unwrap());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    Answer {
        status,
        retry_after,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

async fn refuse(svc: &mut Svc, client: &str, times: usize) {
    for i in 0..times {
        let a = send(svc, get(client, REFUSED, "")).await;
        assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY, "refusal {i}: {}", a.body);
        assert!(a.body.contains("is not allowed"), "{}", a.body);
    }
}

#[tokio::test]
async fn refused_queries_use_up_the_allowance_then_every_query_gets_429() {
    let mut svc = service(&config(60, 3, &[])).await;
    refuse(&mut svc, PROBER, 3).await;

    // Out of allowance: the next query is not even looked at, harmless or not.
    for sql in [REFUSED, PASSES] {
        let a = send(&mut svc, get(PROBER, sql, "")).await;
        assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{sql}: {}", a.body);
        let retry = a.retry_after.expect("Retry-After");
        assert!((55..=60).contains(&retry), "retry-after {retry}");
        let json: serde_json::Value = serde_json::from_str(&a.body).unwrap();
        assert_eq!(json["ok"], false);
        let error = json["error"].as_str().unwrap();
        assert!(error.contains("SQL filter"), "{error}");
        assert!(!error.contains("pg_read_file"), "{error}");
    }
}

#[tokio::test]
async fn a_429_does_not_use_up_more_allowance() {
    let mut svc = service(&config(60, 2, &[])).await;
    refuse(&mut svc, PROBER, 2).await;
    for _ in 0..20 {
        let a = send(&mut svc, get(PROBER, REFUSED, "")).await;
        assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(a.retry_after.unwrap() <= 60, "{:?}", a.retry_after);
    }
}

#[tokio::test]
async fn queries_that_pass_the_filter_never_count() {
    let mut svc = service(&config(60, 2, &[])).await;
    // These pass the filter and fail at the (unreachable) database.
    for i in 0..10 {
        let a = send(&mut svc, get(PROBER, PASSES, "")).await;
        assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY, "query {i}: {}", a.body);
        assert!(!a.body.contains("is not allowed"), "{}", a.body);
    }
    // The whole allowance is still there.
    refuse(&mut svc, PROBER, 2).await;
    let a = send(&mut svc, get(PROBER, PASSES, "")).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn clients_behind_the_proxy_are_counted_separately() {
    let mut svc = service(&config(60, 2, &[])).await;
    refuse(&mut svc, PROBER, 2).await;
    assert_eq!(
        send(&mut svc, get(PROBER, PASSES, "")).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Same TCP peer (the proxy), another caller.
    let a = send(&mut svc, get("198.51.100.9", PASSES, "")).await;
    assert_ne!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", a.body);
    refuse(&mut svc, "198.51.100.9", 2).await;
}

#[tokio::test]
async fn refusals_over_post_count_too() {
    let mut svc = service(&config(60, 2, &[])).await;
    for _ in 0..2 {
        let a = send(&mut svc, post(PROBER, REFUSED)).await;
        assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", a.body);
    }
    assert_eq!(
        send(&mut svc, post(PROBER, PASSES)).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        send(&mut svc, get(PROBER, PASSES, "")).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn refusals_in_live_mode_count_too() {
    // live=true answers 200 with the filter's message in an SSE `error` event:
    // the same oracle, so it draws on the same allowance.
    let mut svc = service(&config(60, 2, &[])).await;
    for _ in 0..2 {
        let a = send(&mut svc, get(PROBER, REFUSED, "&live=true")).await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.body);
        assert!(a.body.contains("event: error") && a.body.contains("is not allowed"), "{}", a.body);
    }
    for extra in ["&live=true", ""] {
        assert_eq!(
            send(&mut svc, get(PROBER, PASSES, extra)).await.status,
            StatusCode::TOO_MANY_REQUESTS
        );
    }
}

#[tokio::test]
async fn every_kind_of_filter_refusal_counts() {
    // The function allowlist, the table allowlist, the statement kind, the
    // lexing guard and a parse error each tell a prober something.
    let refusals = [
        "SELECT version()",
        "SELECT * FROM pg_catalog.pg_tables",
        "DROP TABLE blocks",
        "SELECT 1; SELECT 2",
        "SELECT $$x$$",
        "SELECT FROM WHERE",
        "SELECT current_schema",
    ];
    let mut svc = service(&config(60, refusals.len() as u32, &[])).await;
    for sql in refusals {
        let a = send(&mut svc, get(PROBER, sql, "")).await;
        assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY, "{sql}: {}", a.body);
    }
    let a = send(&mut svc, get(PROBER, PASSES, "")).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", a.body);
}

#[tokio::test]
async fn exempt_client_is_never_refused() {
    let mut svc = service(&config(60, 2, &["159.195.144.236"])).await;
    refuse(&mut svc, "159.195.144.236", 30).await;
}

#[tokio::test]
async fn off_unless_configured() {
    let mut svc = service(&config(0, 0, &[])).await;
    refuse(&mut svc, PROBER, 30).await;
}

#[tokio::test]
async fn the_request_limit_keeps_its_own_count_and_message() {
    let cfg = HttpConfig {
        query_rate_limit_per_minute: 60,
        query_rate_limit_burst: 2,
        ..config(60, 5, &[])
    };
    let mut svc = service(&cfg).await;
    refuse(&mut svc, PROBER, 2).await;
    let a = send(&mut svc, get(PROBER, REFUSED, "")).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(a.body.contains("Rate limit exceeded"), "{}", a.body);
    assert!((1..=2).contains(&a.retry_after.unwrap()), "{:?}", a.retry_after);
}

#[tokio::test]
async fn spoofed_xff_from_a_direct_client_does_not_buy_a_fresh_allowance() {
    // Not behind the trusted proxy: the TCP peer is the client, whatever
    // X-Forwarded-For claims.
    let mut svc = service_for_peer(&config(60, 2, &[]), "203.0.113.50:40000").await;
    refuse(&mut svc, "198.51.100.1", 1).await;
    refuse(&mut svc, "198.51.100.2", 1).await;
    let a = send(&mut svc, get("198.51.100.3", PASSES, "")).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", a.body);
}

#[tokio::test]
async fn a_spoofed_exempt_address_is_still_counted() {
    let mut svc =
        service_for_peer(&config(60, 2, &["159.195.144.236"]), "203.0.113.50:40000").await;
    refuse(&mut svc, "159.195.144.236", 2).await;
    let a = send(&mut svc, get("159.195.144.236", PASSES, "")).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", a.body);
}

// What the handlers count is decided by the error's type, on both engines.
#[test]
fn filter_refusals_are_typed_on_both_engines_and_keep_their_text() {
    use tidx::clickhouse::ClickHouseEngine;
    use tidx::query::QueryRejected;

    for sql in [REFUSED, "SELECT current_role", "DROP TABLE blocks", "SELECT $$x$$", "SELECT FROM WHERE"] {
        let pg = tidx::service::prepare_public_sql_postgres(sql, &[]).unwrap_err();
        assert!(pg.is::<QueryRejected>(), "postgres {sql}: {pg:?}");
        let ch = ClickHouseEngine::prepare_public_sql(sql, &[], 100).unwrap_err();
        assert!(ch.is::<QueryRejected>(), "clickhouse {sql}: {ch:?}");
    }
    let err = tidx::service::prepare_public_sql_postgres(REFUSED, &[]).unwrap_err();
    assert_eq!(err.to_string(), "Function 'pg_read_file' is not allowed");
    assert_eq!(format!("{err:#}"), "Function 'pg_read_file' is not allowed");

    // A bad ?signature= is refused before the database too.
    let err = tidx::service::prepare_public_sql_postgres("SELECT * FROM Transfer", &["not a signature"])
        .unwrap_err();
    assert!(err.is::<QueryRejected>(), "{err:?}");

    assert!(tidx::service::prepare_public_sql_postgres(PASSES, &[]).is_ok());
    assert!(ClickHouseEngine::prepare_public_sql(PASSES, &[], 100).is_ok());
}
