//! The explorer page reads through fixed, named queries instead of sending
//! its own SQL to `/query`, so `/query` can require an API key without
//! breaking the public explorer. The browser picks a query by name and passes
//! typed values; the server holds the SQL.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
use axum::http::{Request, StatusCode};
use common::testdb::TestDb;
use serial_test::serial;
use tower::Service;

use tidx::api;
use tidx::broadcast::Broadcaster;
use tidx::config::HttpConfig;
use tidx::db::Pool;

const CADDY: &str = "172.18.0.4:40000";
const CLIENT: &str = "203.0.113.9";
const CHAIN: u64 = 1;

/// Query name, its parameters, and what the case is about.
type Case<'a> = (&'a str, Vec<(&'a str, String)>, &'a str);

type Svc = <IntoMakeServiceWithConnectInfo<Router, SocketAddr> as Service<SocketAddr>>::Response;

async fn service(pool: Pool, config: &HttpConfig) -> Svc {
    let router = api::router_with_options(
        HashMap::from([(CHAIN, pool)]),
        HashMap::new(),
        HashMap::new(),
        CHAIN,
        Arc::new(Broadcaster::new()),
        HashMap::new(),
        config,
    );
    let mut svc = router.into_make_service_with_connect_info::<SocketAddr>();
    svc.call(CADDY.parse::<SocketAddr>().unwrap())
        .await
        .unwrap()
}

fn unreachable_pool() -> Pool {
    let mut cfg = deadpool_postgres::Config::new();
    cfg.host = Some("127.0.0.1".to_string());
    cfg.port = Some(1);
    cfg.user = Some("nobody".to_string());
    cfg.dbname = Some("none".to_string());
    cfg.create_pool(
        Some(deadpool_postgres::Runtime::Tokio1),
        tokio_postgres::NoTls,
    )
    .unwrap()
}

fn base_config() -> HttpConfig {
    HttpConfig {
        trusted_cidrs: vec!["172.16.0.0/12".to_string()],
        ..HttpConfig::default()
    }
}

struct Answer {
    status: StatusCode,
    json: serde_json::Value,
}

async fn get(svc: &mut Svc, uri: &str) -> Answer {
    let req = Request::builder()
        .uri(uri)
        .header("x-forwarded-for", CLIENT)
        .body(Body::empty())
        .unwrap();
    let resp = svc.call(req).await.unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let json = serde_json::from_slice(&body)
        .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&body).into_owned()));
    Answer { status, json }
}

fn named(name: &str, params: &[(&str, String)]) -> String {
    let mut q = form_urlencoded::Serializer::new(String::new());
    q.append_pair("chainId", &CHAIN.to_string());
    for (k, v) in params {
        q.append_pair(k, v);
    }
    format!("/explore/api/q/{name}?{}", q.finish())
}

struct KeyFile(std::path::PathBuf);

impl KeyFile {
    fn required() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tidx-explorer-named-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("query-keys.toml"),
            "required = true\n\n[keys]\nsomeone = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n",
        )
        .unwrap();
        Self(dir)
    }

    fn path(&self) -> String {
        self.0
            .join("query-keys.toml")
            .to_string_lossy()
            .into_owned()
    }
}

impl Drop for KeyFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 60 synthetic transactions in 12 blocks, each with logs: two full pages.
/// At least 10 blocks, so suites that run after this one on the same database
/// still count it as seeded.
async fn seeded() -> TestDb {
    let db = TestDb::empty().await;
    db.truncate_all().await;
    common::seed::seed(&db.pool, &common::seed::SeedConfig::new(60, 5))
        .await
        .unwrap();
    db
}

/// A block with transactions and logs, one of its transactions, and an
/// address that sent one: values each page of the explorer would be opened on.
async fn sample(pool: &Pool) -> (i64, String, String) {
    let c = pool.get().await.unwrap();
    let row = c
        .query_one(
            "SELECT t.block_num, encode(t.hash, 'hex'), encode(t.\"from\", 'hex') \
             FROM txs t JOIN logs l ON l.tx_hash = t.hash \
             ORDER BY t.block_num DESC LIMIT 1",
            &[],
        )
        .await
        .expect("the seeded test database has a transaction with logs");
    (row.get(0), row.get(1), row.get(2))
}

#[tokio::test]
#[serial(db)]
async fn the_explorer_still_works_when_query_needs_a_key() {
    let db = seeded().await;
    let (block, tx, address) = sample(&db.pool).await;
    let keys = KeyFile::required();
    let config = HttpConfig {
        query_keys_file: Some(keys.path()),
        ..base_config()
    };
    let mut svc = service(db.pool.clone(), &config).await;

    let sql = form_urlencoded::byte_serialize(b"SELECT 1").collect::<String>();
    let refused = get(&mut svc, &format!("/query?chainId={CHAIN}&sql={sql}")).await;
    assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.json);

    let cases: Vec<(&str, Vec<(&str, String)>)> = vec![
        ("home_recent_txs", vec![]),
        ("blocks_page", vec![("page", "1".into())]),
        ("txs_page", vec![("page", "2".into())]),
        ("block", vec![("block", block.to_string())]),
        (
            "block_txs",
            vec![("block", block.to_string()), ("page", "1".into())],
        ),
        ("block_withdrawals", vec![("block", block.to_string())]),
        ("block_counts", vec![("block", block.to_string())]),
        ("tx", vec![("tx", tx.clone())]),
        ("tx_logs", vec![("tx", format!("0x{tx}"))]),
        ("tx_kaspa_submission", vec![("tx", tx.clone())]),
        ("address_summary", vec![("address", address.clone())]),
        (
            "address_txs",
            vec![("address", address.clone()), ("page", "1".into())],
        ),
        (
            "address_logs",
            vec![("address", address.clone()), ("page", "1".into())],
        ),
        (
            "address_kaspa_entries",
            vec![("address", address.clone()), ("page", "1".into())],
        ),
        ("contract_recent_logs", vec![("address", address.clone())]),
        ("token_summary", vec![("address", address.to_uppercase())]),
    ];
    for (name, params) in &cases {
        let a = get(&mut svc, &named(name, params)).await;
        assert_eq!(a.status, StatusCode::OK, "{name}: {}", a.json);
        assert_eq!(a.json["ok"], true, "{name}: {}", a.json);
        assert!(a.json["columns"].is_array(), "{name}: {}", a.json);
    }

    let rows = |a: &Answer| a.json["row_count"].as_u64().unwrap();
    let a = get(&mut svc, &named("block", &[("block", block.to_string())])).await;
    assert_eq!(rows(&a), 1, "the block is found: {}", a.json);
    let a = get(&mut svc, &named("tx", &[("tx", tx.clone())])).await;
    assert_eq!(rows(&a), 1, "the transaction is found: {}", a.json);
    let a = get(&mut svc, &named("tx_logs", &[("tx", tx.clone())])).await;
    assert!(rows(&a) >= 1, "its logs are found: {}", a.json);
    let a = get(
        &mut svc,
        &named(
            "address_txs",
            &[("address", address.clone()), ("page", "1".into())],
        ),
    )
    .await;
    assert!(
        rows(&a) >= 1,
        "the sender's transactions are found: {}",
        a.json
    );
}

#[tokio::test]
#[serial(db)]
async fn pages_move_through_the_list() {
    let db = seeded().await;
    let mut svc = service(db.pool.clone(), &base_config()).await;
    let hashes = |a: &Answer| {
        a.json["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r[2].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let one = get(&mut svc, &named("txs_page", &[("page", "1".into())])).await;
    let two = get(&mut svc, &named("txs_page", &[("page", "2".into())])).await;
    assert_eq!(one.json["columns"][2], "hash", "{}", one.json);
    let (one, two) = (hashes(&one), hashes(&two));
    assert_eq!(one.len(), 25, "a full first page");
    assert!(!two.is_empty(), "the seeded database has a second page");
    assert!(
        one.iter().all(|h| !two.contains(h)),
        "page 2 starts after page 1"
    );
}

#[tokio::test]
async fn bad_values_are_refused_before_any_database_work() {
    let mut svc = service(unreachable_pool(), &base_config()).await;
    let tx = "ab".repeat(32);
    let address = "cd".repeat(20);
    let cases: Vec<Case> = vec![
        ("no_such_query", vec![], "unknown name"),
        ("tx", vec![], "missing tx"),
        ("tx", vec![("tx", "ab".repeat(31))], "short tx"),
        ("tx", vec![("tx", format!("{tx}00"))], "long tx"),
        ("tx", vec![("tx", format!("'{}", &tx[1..]))], "quote in tx"),
        ("tx", vec![("tx", format!("{}zz", &tx[..62]))], "non-hex tx"),
        (
            "address_txs",
            vec![("address", address[2..].to_string())],
            "short address",
        ),
        (
            "address_txs",
            vec![("address", format!("{address}') OR true --"))],
            "SQL in address",
        ),
        ("block", vec![], "missing block"),
        ("block", vec![("block", "1 OR 1=1".into())], "SQL in block"),
        ("block", vec![("block", "-1".into())], "negative block"),
        ("block", vec![("block", "1.5".into())], "fractional block"),
        (
            "block",
            vec![("block", u64::MAX.to_string())],
            "block past bigint",
        ),
        ("blocks_page", vec![("page", "0".into())], "page 0"),
        (
            "blocks_page",
            vec![("page", "1001".into())],
            "page past the cap",
        ),
        (
            "blocks_page",
            vec![("page", "1; SELECT 1".into())],
            "SQL in page",
        ),
    ];
    for (name, params, what) in &cases {
        let a = get(&mut svc, &named(name, params)).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{what}: {}", a.json);
    }

    let a = get(&mut svc, "/explore/api/q/no_such_query%27%20OR%201").await;
    let text = a.json.to_string();
    assert!(
        !text.contains("OR 1") && !text.contains("no_such_query"),
        "the error does not repeat what was sent: {text}"
    );
}

#[tokio::test]
async fn the_explorer_queries_share_the_query_rate_limit() {
    let config = HttpConfig {
        query_rate_limit_per_minute: 2,
        query_rate_limit_burst: 2,
        ..base_config()
    };
    let mut svc = service(unreachable_pool(), &config).await;
    let refused = |a: &Answer| a.status == StatusCode::TOO_MANY_REQUESTS;
    for _ in 0..2 {
        let a = get(&mut svc, "/explore/api/q/no_such_query").await;
        assert!(!refused(&a), "within the limit: {}", a.json);
    }
    let a = get(&mut svc, "/explore/api/q/no_such_query").await;
    assert!(refused(&a), "over the limit: {} {}", a.status, a.json);

    let sql = form_urlencoded::byte_serialize(b"SELECT 1").collect::<String>();
    let a = get(&mut svc, &format!("/query?chainId={CHAIN}&sql={sql}")).await;
    assert!(
        refused(&a),
        "/query shares the same allowance: {}",
        a.status
    );
}

#[tokio::test]
async fn bad_requests_use_up_the_refused_allowance() {
    let config = HttpConfig {
        query_rejected_limit_per_hour: 1,
        query_rejected_limit_burst: 2,
        ..base_config()
    };
    let mut svc = service(unreachable_pool(), &config).await;
    for uri in ["/explore/api/q/no_such_query", "/explore/api/q/tx?tx=zz"] {
        let a = get(&mut svc, uri).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{uri}: {}", a.json);
    }
    let a = get(&mut svc, "/explore/api/q/home_recent_txs").await;
    assert_eq!(
        a.status,
        StatusCode::TOO_MANY_REQUESTS,
        "allowance used up: {}",
        a.json
    );
    let sql = form_urlencoded::byte_serialize(b"SELECT 1").collect::<String>();
    let a = get(&mut svc, &format!("/query?chainId={CHAIN}&sql={sql}")).await;
    assert_eq!(
        a.status,
        StatusCode::TOO_MANY_REQUESTS,
        "/query shares the allowance: {}",
        a.json
    );
}
