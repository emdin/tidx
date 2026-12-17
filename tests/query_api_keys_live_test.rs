//! A live `/query` stream outlives the request that opened it, so its API key
//! is checked again before each update: revoking the key, or requiring one,
//! ends streams that are already open.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use axum::http::{Request, StatusCode};
use futures::StreamExt;
use serial_test::serial;
use sha2::{Digest, Sha256};
use tower::Service;

use common::testdb::TestDb;
use tidx::api;
use tidx::broadcast::{BlockUpdate, Broadcaster};
use tidx::config::HttpConfig;

const KEY_A: &str = "tidx_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY_B: &str = "tidx_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct KeyFile {
    dir: PathBuf,
    path: PathBuf,
}

impl KeyFile {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tidx-query-keys-live-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("query-keys.toml");
        Self { dir, path }
    }

    fn list(&self, required: bool, keys: &[(&str, &str)]) {
        let mut s = format!("required = {required}\n[keys]\n");
        for (name, key) in keys {
            s.push_str(&format!(
                "{name} = \"{}\"\n",
                hex::encode(Sha256::digest(key.as_bytes()))
            ));
        }
        let tmp = self.dir.join("next.tmp");
        std::fs::write(&tmp, s).unwrap();
        std::fs::rename(&tmp, &self.path).unwrap();
    }
}

impl Drop for KeyFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn update(block_num: u64) -> BlockUpdate {
    BlockUpdate {
        chain_id: 1,
        block_num,
        block_hash: format!("0x{block_num:064x}"),
        tx_count: 0,
        log_count: 0,
        timestamp: 0,
    }
}

/// The next SSE event's name and data, skipping keep-alive comments; `None`
/// when the stream has ended.
async fn next_event(body: &mut BodyDataStream) -> Option<(String, String)> {
    let mut buf = String::new();
    loop {
        let chunk = tokio::time::timeout(Duration::from_secs(10), body.next())
            .await
            .expect("no SSE event within 10 s")?
            .unwrap();
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(end) = buf.find("\n\n") {
            let frame: String = buf.drain(..end + 2).collect();
            let mut event = String::new();
            let mut data = String::new();
            for line in frame.lines() {
                if let Some(v) = line.strip_prefix("event:") {
                    event = v.trim().to_string();
                } else if let Some(v) = line.strip_prefix("data:") {
                    data.push_str(v.trim());
                }
            }
            if !event.is_empty() {
                return Some((event, data));
            }
        }
    }
}

async fn open_stream(
    keys: &KeyFile,
    broadcaster: Arc<Broadcaster>,
    pool: tidx::db::Pool,
    key: &str,
) -> BodyDataStream {
    let config = HttpConfig {
        query_keys_file: Some(keys.path.to_string_lossy().into_owned()),
        ..HttpConfig::default()
    };
    let router = api::router_with_options(
        HashMap::from([(1, pool)]),
        HashMap::new(),
        HashMap::new(),
        1,
        broadcaster,
        HashMap::new(),
        &config,
    );
    let mut make = router.into_make_service_with_connect_info::<SocketAddr>();
    let mut svc = make
        .call(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .unwrap();
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("chainId", "1")
        .append_pair("sql", "SELECT num FROM blocks")
        .append_pair("live", "true")
        .finish();
    let resp = svc
        .call(
            Request::builder()
                .uri(format!("/query?{query}"))
                .header("authorization", format!("Bearer {key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = resp.into_body().into_data_stream();
    let (event, data) = next_event(&mut body).await.expect("initial result");
    assert_eq!(event, "result", "{data}");
    body
}

/// The stream only reacts to blocks past the head it saw when it opened.
async fn head(pool: &tidx::db::Pool) -> u64 {
    tidx::service::get_all_status(pool)
        .await
        .unwrap()
        .first()
        .map_or(0, |s| s.synced_num as u64)
}

#[tokio::test]
#[serial(db)]
async fn revoking_a_key_ends_its_open_live_streams() {
    let db = TestDb::empty().await;
    let keys = KeyFile::new();
    keys.list(false, &[("sentinel", KEY_A)]);
    let broadcaster = Arc::new(Broadcaster::new());
    let mut body = open_stream(&keys, broadcaster.clone(), db.pool.clone(), KEY_A).await;
    let head = head(&db.pool).await;

    broadcaster.send(update(head + 1));
    let (event, data) = next_event(&mut body).await.expect("update while listed");
    assert_eq!(event, "result", "{data}");

    keys.list(false, &[("doozer", KEY_B)]);
    broadcaster.send(update(head + 2));
    let (event, data) = next_event(&mut body).await.expect("error event");
    assert_eq!(event, "error", "{data}");
    assert!(data.contains("Invalid API key"), "{data}");
    assert!(next_event(&mut body).await.is_none(), "stream kept going");
}

#[tokio::test]
#[serial(db)]
async fn a_stream_with_a_listed_key_keeps_going() {
    let db = TestDb::empty().await;
    let keys = KeyFile::new();
    keys.list(false, &[("sentinel", KEY_A)]);
    let broadcaster = Arc::new(Broadcaster::new());
    let mut body = open_stream(&keys, broadcaster.clone(), db.pool.clone(), KEY_A).await;
    let head = head(&db.pool).await;

    // Requiring a key, or adding others, does not touch a listed one.
    keys.list(true, &[("sentinel", KEY_A), ("doozer", KEY_B)]);
    for block in 1..=3 {
        broadcaster.send(update(head + block));
        let (event, data) = next_event(&mut body).await.expect("update");
        assert_eq!(event, "result", "block {block}: {data}");
    }
}
