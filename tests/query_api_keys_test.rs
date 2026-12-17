//! API keys for `/query`.
//!
//! Every `/query` filter bypass so far came from an anonymous caller. Keys
//! let the known clients be told apart from everyone else, then (with
//! `required = true`) shut everyone else out. The list is re-read on every
//! request, so keys can be added, revoked and required without a restart.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
use axum::http::{Request, StatusCode};
use sha2::{Digest, Sha256};
use tower::Service;

use tidx::api;
use tidx::broadcast::Broadcaster;
use tidx::config::HttpConfig;
use tidx::db::Pool;

const CADDY: &str = "172.18.0.4:40000";
const CLIENT: &str = "203.0.113.7";
/// Refused by the SQL filter, which runs after the key check: a 422 here
/// means the request got past the key check, without needing a database.
const PAST_THE_KEY_CHECK: &str = "SELECT pg_read_file('/etc/passwd')";

const KEY_A: &str = "tidx_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const KEY_B: &str = "tidx_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const KEY_C: &str = "tidx_cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}

struct KeyFile {
    dir: PathBuf,
    path: PathBuf,
}

impl KeyFile {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tidx-query-keys-{name}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("query-keys.toml");
        Self { dir, path }
    }

    fn write(&self, contents: &str) {
        std::fs::write(&self.path, contents).unwrap();
    }

    fn list(&self, required: bool, keys: &[(&str, &str)]) {
        self.write(&list_text(required, keys));
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for KeyFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn list_text(required: bool, keys: &[(&str, &str)]) -> String {
    let mut s = format!("required = {required}\n\n[keys]\n");
    for (name, key) in keys {
        s.push_str(&format!("{name} = \"{}\"\n", hash(key)));
    }
    s
}

/// How the host tool writes the list: a new file renamed over the old one,
/// so a reader sees the old list or the new one, never part of one.
fn write_atomically(path: &Path, contents: &str, n: u64) {
    let tmp = path.with_extension(format!("tmp{n}"));
    std::fs::write(&tmp, contents).unwrap();
    std::fs::rename(&tmp, path).unwrap();
}

fn config(keys: Option<&Path>) -> HttpConfig {
    HttpConfig {
        trusted_cidrs: vec!["172.16.0.0/12".to_string()],
        query_keys_file: keys.map(|p| p.to_string_lossy().into_owned()),
        ..HttpConfig::default()
    }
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

type Svc = <IntoMakeServiceWithConnectInfo<Router, SocketAddr> as Service<SocketAddr>>::Response;

async fn service(config: &HttpConfig) -> Svc {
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
    svc.call(CADDY.parse::<SocketAddr>().unwrap())
        .await
        .unwrap()
}

fn get(auth: Option<&str>, extra: &str) -> Request<Body> {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("chainId", "1")
        .append_pair("sql", PAST_THE_KEY_CHECK)
        .finish();
    let mut req = Request::builder()
        .uri(format!("/query?{query}{extra}"))
        .header("x-forwarded-for", CLIENT);
    if let Some(auth) = auth {
        req = req.header("authorization", auth);
    }
    req.body(Body::empty()).unwrap()
}

fn post(auth: Option<&str>) -> Request<Body> {
    let mut req = Request::builder()
        .method("POST")
        .uri("/query")
        .header("content-type", "application/json")
        .header("x-forwarded-for", CLIENT);
    if let Some(auth) = auth {
        req = req.header("authorization", auth);
    }
    req.body(Body::from(
        serde_json::json!({ "chainId": 1, "sql": PAST_THE_KEY_CHECK }).to_string(),
    ))
    .unwrap()
}

fn bearer(key: &str) -> String {
    format!("Bearer {key}")
}

struct Answer {
    status: StatusCode,
    www_authenticate: Option<String>,
    body: String,
}

async fn send(svc: &mut Svc, request: Request<Body>) -> Answer {
    let resp = svc.call(request).await.unwrap();
    let status = resp.status();
    let www_authenticate = resp
        .headers()
        .get("www-authenticate")
        .map(|v| v.to_str().unwrap().to_string());
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    Answer {
        status,
        www_authenticate,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

fn assert_past(a: &Answer, what: &str) {
    assert_eq!(
        a.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{what}: {}",
        a.body
    );
    assert!(a.body.contains("is not allowed"), "{what}: {}", a.body);
}

fn assert_invalid_key(a: &Answer, what: &str) {
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{what}: {}", a.body);
    assert_eq!(a.www_authenticate.as_deref(), Some("Bearer"), "{what}");
    let json: serde_json::Value = serde_json::from_str(&a.body).unwrap();
    assert_eq!(json["ok"], false, "{what}");
    assert_eq!(json["error"], "Invalid API key", "{what}");
}

fn assert_key_required(a: &Answer, what: &str) {
    assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{what}: {}", a.body);
    assert_eq!(a.www_authenticate.as_deref(), Some("Bearer"), "{what}");
    assert!(
        a.body.contains("Authorization: Bearer"),
        "{what}: {}",
        a.body
    );
}

fn assert_unavailable(a: &Answer, what: &str) {
    assert_eq!(
        a.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{what}: {}",
        a.body
    );
    assert!(
        !a.body.contains("query-keys"),
        "{what}: path leaked: {}",
        a.body
    );
}

#[tokio::test]
async fn without_a_key_file_nothing_changes() {
    let mut svc = service(&config(None)).await;
    assert_past(&send(&mut svc, get(None, "")).await, "keyless");
    assert_past(
        &send(&mut svc, get(Some("Bearer whatever"), "")).await,
        "a header is ignored",
    );
}

#[tokio::test]
async fn a_listed_key_gets_through_on_get_post_and_live() {
    let keys = KeyFile::new("listed");
    keys.list(true, &[("sentinel", KEY_A), ("doozer", KEY_B)]);
    let mut svc = service(&config(Some(keys.path()))).await;

    for key in [KEY_A, KEY_B] {
        assert_past(&send(&mut svc, get(Some(&bearer(key)), "")).await, "GET");
        assert_past(&send(&mut svc, post(Some(&bearer(key)))).await, "POST");
    }
    // Scheme is case-insensitive and surrounding blanks don't matter.
    assert_past(
        &send(&mut svc, get(Some(&format!("bearer  {KEY_A} ")), "")).await,
        "lowercase scheme",
    );
    // Live queries go through the same gate.
    let a = send(&mut svc, get(None, "&live=true")).await;
    assert_key_required(&a, "live without a key");
}

#[tokio::test]
async fn uppercase_hashes_are_accepted() {
    let keys = KeyFile::new("upper");
    keys.write(&format!(
        "required = true\n[keys]\nsentinel = \"{}\"\n",
        hash(KEY_A).to_uppercase()
    ));
    let mut svc = service(&config(Some(keys.path()))).await;
    assert_past(
        &send(&mut svc, get(Some(&bearer(KEY_A)), "")).await,
        "upper",
    );
}

#[tokio::test]
async fn a_wrong_or_malformed_key_gets_401() {
    let keys = KeyFile::new("wrong");
    keys.list(false, &[("sentinel", KEY_A)]);
    let mut svc = service(&config(Some(keys.path()))).await;

    let wrong = [
        bearer(KEY_B),
        bearer(&KEY_A.to_uppercase()),
        bearer(&KEY_A[..KEY_A.len() - 1]),
        // The hash itself is not the key.
        bearer(&hash(KEY_A)),
        format!("Basic {KEY_A}"),
        KEY_A.to_string(),
        "Bearer".to_string(),
        "Bearer ".to_string(),
        String::new(),
    ];
    for auth in &wrong {
        let a = send(&mut svc, get(Some(auth), "")).await;
        assert_invalid_key(&a, auth);
        assert!(!a.body.contains("aaaa"), "key echoed: {}", a.body);
        assert_invalid_key(&send(&mut svc, post(Some(auth))).await, auth);
    }
    // Not required yet: no header at all still gets through.
    assert_past(&send(&mut svc, get(None, "")).await, "keyless");
}

#[tokio::test]
async fn requiring_a_key_takes_effect_without_a_restart() {
    let keys = KeyFile::new("require");
    keys.list(false, &[("sentinel", KEY_A)]);
    let mut svc = service(&config(Some(keys.path()))).await;
    assert_past(&send(&mut svc, get(None, "")).await, "optional");

    keys.list(true, &[("sentinel", KEY_A)]);
    assert_key_required(&send(&mut svc, get(None, "")).await, "GET");
    assert_key_required(&send(&mut svc, post(None)).await, "POST");
    assert_past(
        &send(&mut svc, get(Some(&bearer(KEY_A)), "")).await,
        "keyed",
    );

    keys.list(false, &[("sentinel", KEY_A)]);
    assert_past(&send(&mut svc, get(None, "")).await, "optional again");
}

#[tokio::test]
async fn keys_are_added_and_revoked_without_a_restart() {
    let keys = KeyFile::new("rotate");
    keys.list(true, &[("sentinel", KEY_A)]);
    let mut svc = service(&config(Some(keys.path()))).await;
    assert_invalid_key(
        &send(&mut svc, get(Some(&bearer(KEY_B)), "")).await,
        "B unlisted",
    );

    keys.list(true, &[("sentinel", KEY_A), ("doozer", KEY_B)]);
    assert_past(
        &send(&mut svc, get(Some(&bearer(KEY_B)), "")).await,
        "B added",
    );

    keys.list(true, &[("doozer", KEY_B)]);
    assert_invalid_key(
        &send(&mut svc, get(Some(&bearer(KEY_A)), "")).await,
        "A revoked",
    );

    // Rewritten in place with the same length right away: the size and
    // timestamp may not change, the contents do.
    keys.list(true, &[("doozer", KEY_C)]);
    assert_invalid_key(
        &send(&mut svc, get(Some(&bearer(KEY_B)), "")).await,
        "B replaced",
    );
    assert_past(&send(&mut svc, get(Some(&bearer(KEY_C)), "")).await, "C");
}

#[tokio::test]
async fn a_broken_edit_keeps_the_previous_list() {
    let keys = KeyFile::new("broken");
    keys.list(true, &[("sentinel", KEY_A)]);
    let mut svc = service(&config(Some(keys.path()))).await;
    assert_past(
        &send(&mut svc, get(Some(&bearer(KEY_A)), "")).await,
        "start",
    );

    let broken = [
        "required = true\n[keys\nsentinel = \"x\"\n".to_string(),
        format!(
            "required = true\n[keys]\ndoozer = \"{}\"\nbad = \"abc\"\n",
            hash(KEY_B)
        ),
        String::new(),
    ];
    for contents in &broken {
        keys.write(contents);
        assert_past(
            &send(&mut svc, get(Some(&bearer(KEY_A)), "")).await,
            &format!("after {contents:?}"),
        );
        assert_invalid_key(
            &send(&mut svc, get(Some(&bearer(KEY_B)), "")).await,
            &format!("B after {contents:?}"),
        );
    }
    std::fs::remove_file(keys.path()).unwrap();
    assert_past(
        &send(&mut svc, get(Some(&bearer(KEY_A)), "")).await,
        "file gone",
    );

    keys.list(true, &[("doozer", KEY_B)]);
    assert_past(
        &send(&mut svc, get(Some(&bearer(KEY_B)), "")).await,
        "fixed",
    );
    assert_invalid_key(
        &send(&mut svc, get(Some(&bearer(KEY_A)), "")).await,
        "A gone",
    );
}

#[tokio::test]
async fn an_unreadable_list_at_startup_fails_closed_until_fixed() {
    let keys = KeyFile::new("startup");
    let mut svc = service(&config(Some(keys.path()))).await;
    assert_unavailable(&send(&mut svc, get(None, "")).await, "keyless");
    assert_unavailable(
        &send(&mut svc, get(Some(&bearer(KEY_A)), "")).await,
        "keyed",
    );

    keys.list(false, &[("sentinel", KEY_A)]);
    assert_past(&send(&mut svc, get(None, "")).await, "keyless after fix");
    assert_past(
        &send(&mut svc, get(Some(&bearer(KEY_A)), "")).await,
        "keyed after fix",
    );
}

#[tokio::test]
async fn lists_with_mistakes_are_refused_whole() {
    let a = hash(KEY_A);
    let cases = [
        (
            "typo in required",
            format!("requred = false\n[keys]\nsentinel = \"{a}\"\n"),
        ),
        (
            "unknown section",
            format!("required = false\n[key]\nsentinel = \"{a}\"\n"),
        ),
        (
            "required not a bool",
            format!("required = \"no\"\n[keys]\nsentinel = \"{a}\"\n"),
        ),
        (
            "short hash",
            format!("required = false\n[keys]\nsentinel = \"{}\"\n", &a[..63]),
        ),
        (
            "not hex",
            format!("required = false\n[keys]\nsentinel = \"{}z\"\n", &a[..63]),
        ),
        (
            "plain key",
            format!("required = false\n[keys]\nsentinel = \"{KEY_A}\"\n"),
        ),
        (
            "same hash twice",
            format!("required = false\n[keys]\nsentinel = \"{a}\"\ndoozer = \"{a}\"\n"),
        ),
        (
            "bad name",
            format!("required = false\n[keys]\n\"two words\" = \"{a}\"\n"),
        ),
        (
            "empty name",
            format!("required = false\n[keys]\n\"\" = \"{a}\"\n"),
        ),
        (
            "long name",
            format!("required = false\n[keys]\n{} = \"{a}\"\n", "n".repeat(65)),
        ),
        ("required missing", format!("[keys]\nsentinel = \"{a}\"\n")),
    ];
    for (what, contents) in &cases {
        let keys = KeyFile::new("mistakes");
        keys.write(contents);
        let mut svc = service(&config(Some(keys.path()))).await;
        assert_unavailable(&send(&mut svc, get(None, "")).await, what);
        assert_unavailable(&send(&mut svc, get(Some(&bearer(KEY_A)), "")).await, what);
    }

    // An empty list is valid: with required = true nobody gets in.
    let keys = KeyFile::new("empty");
    keys.write("required = true\n[keys]\n");
    let mut svc = service(&config(Some(keys.path()))).await;
    assert_key_required(&send(&mut svc, get(None, "")).await, "empty list");
}

#[tokio::test]
async fn wrong_keys_use_up_the_refused_allowance() {
    let keys = KeyFile::new("allowance");
    keys.list(false, &[("sentinel", KEY_A)]);
    let cfg = HttpConfig {
        query_rejected_limit_per_hour: 60,
        query_rejected_limit_burst: 2,
        ..config(Some(keys.path()))
    };
    let mut svc = service(&cfg).await;
    for i in 0..2 {
        assert_invalid_key(
            &send(&mut svc, get(Some(&bearer(KEY_B)), "")).await,
            &format!("wrong key {i}"),
        );
    }
    let a = send(&mut svc, get(Some(&bearer(KEY_A)), "")).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", a.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_during_rewrites_always_see_a_whole_list() {
    let keys = KeyFile::new("concurrent");
    keys.list(true, &[("sentinel", KEY_A)]);
    let svc = service(&config(Some(keys.path()))).await;

    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let path = keys.path().to_owned();
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut n = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let listed: &[(&str, &str)] = if n % 2 == 0 {
                    &[("sentinel", KEY_A), ("doozer", KEY_B)]
                } else {
                    &[("sentinel", KEY_A)]
                };
                write_atomically(&path, &list_text(true, listed), n);
                n += 1;
            }
            n
        })
    };

    let mut tasks = Vec::new();
    for _ in 0..8 {
        let mut svc = svc.clone();
        tasks.push(tokio::spawn(async move {
            for i in 0..200 {
                let a = send(&mut svc, get(Some(&bearer(KEY_A)), "")).await;
                assert_past(&a, &format!("request {i}"));
                let a = send(&mut svc, get(None, "")).await;
                assert_key_required(&a, &format!("keyless {i}"));
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let writes = writer.join().unwrap();
    assert!(writes > 10, "only {writes} rewrites happened");
}
