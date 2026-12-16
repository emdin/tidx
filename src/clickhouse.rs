//! ClickHouse OLAP engine for analytical queries.
//!
//! Reads from tables populated by the direct-write ClickHouseSink.
//! Provides vectorized columnar execution for OLAP queries.
//!
//! Supports multiple ClickHouse instances per chain with failover:
//! queries go to the primary instance and automatically fail over
//! to secondary instances if the primary is unavailable.

use anyhow::{Result, anyhow};
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing::{error, warn};

use crate::config::ClickHouseConfig;
use crate::query::{
    enforce_limit_probe, extract_raw_column_predicates, normalize_hex_literals_clickhouse,
    recheck_rewritten_sql, reject_ambiguous_lexing, validate_query_with_cap, EventSignature, SqlEngine,
    HARD_LIMIT_CLICKHOUSE,
};

/// Credentials sent as `X-ClickHouse-User` / `X-ClickHouse-Key`.
#[derive(Clone, Default)]
struct Credentials {
    user: Option<String>,
    password: Option<String>,
}

/// A single ClickHouse instance (connection + URL).
struct Instance {
    http_client: reqwest::Client,
    url: String,
    /// tidx's own user: sync writes and trusted DDL (`views.rs`).
    main: Credentials,
    /// Public `/query` user; same as `main` when `query_user` is not configured.
    public: Credentials,
}

/// ClickHouse engine for OLAP queries.
///
/// When multiple instances are configured, queries are sent to the active
/// instance (starting with the primary). On connection failure the engine
/// automatically tries the next instance in order.
pub struct ClickHouseEngine {
    instances: Vec<Instance>,
    /// Index of the currently active instance (0 = primary).
    active: AtomicUsize,
    /// Database name for this chain (e.g., "tidx_4217" for chain 4217)
    database: String,
}

impl ClickHouseEngine {
    /// Create a new ClickHouse engine for the given chain.
    /// The primary URL comes from `config.url`; additional failover URLs
    /// come from `config.failover_urls`.
    pub fn new(config: &ClickHouseConfig, chain_id: u64) -> Result<Self> {
        let database = config
            .database
            .clone()
            .unwrap_or_else(|| format!("tidx_{chain_id}"));

        let main = Credentials {
            user: config.user.clone(),
            password: config.resolved_password()?,
        };
        let public = match &config.query_user {
            Some(user) => Credentials {
                user: Some(user.clone()),
                password: config.resolved_query_password()?,
            },
            None => main.clone(),
        };
        let mut instances = Vec::new();
        for url in config.all_urls() {
            instances.push(Self::make_instance(url, main.clone(), public.clone())?);
        }

        Ok(Self {
            instances,
            active: AtomicUsize::new(0),
            database,
        })
    }

    fn make_instance(url: &str, main: Credentials, public: Credentials) -> Result<Instance> {
        let http_client = reqwest::Client::builder()
            .pool_max_idle_per_host(4)
            .build()
            .map_err(|e| anyhow!("Failed to create HTTP client: {e}"))?;
        Ok(Instance {
            http_client,
            url: url.to_string(),
            main,
            public,
        })
    }

    /// Get the database name.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// Prefix `sql` with the event CTEs derived from `signatures`, so that
    /// `FROM <EventName>` resolves. Pure; no I/O.
    fn wrap_signatures(sql: &str, signatures: &[&str]) -> Result<String> {
        if signatures.is_empty() {
            return Ok(sql.to_string());
        }
        let sigs: Vec<EventSignature> = signatures
            .iter()
            .map(|s| EventSignature::parse(s))
            .collect::<Result<_>>()?;

        let sql = sigs.iter().fold(sql.to_string(), |sql, sig| {
            sig.rewrite_filters_for_pushdown(&sig.normalize_table_references(&sql))
        });
        let pushdown = extract_raw_column_predicates(&sql);
        let ctes: Vec<String> = sigs
            .iter()
            .map(|sig| sig.to_cte_sql_clickhouse_with_pushdown(None, &pushdown))
            .collect();
        Ok(format!("WITH {} {sql}", ctes.join(", ")))
    }

    /// Everything the PUBLIC `/query` path must do to untrusted SQL before it
    /// touches ClickHouse, as a pure function so it is unit-testable without a
    /// live server: CTE-wrap, run the same allowlist validator Postgres uses,
    /// enforce the row cap, fold hex literals, then check the text that will run
    /// (`recheck_rewritten_sql`). Mirrors `service::finalize_public_sql_postgres`.
    ///
    /// This exists because the ClickHouse path previously ran NO validation —
    /// `engine=clickhouse` could read `system.tables`, and the server runs as
    /// `default` with `readonly=0`. Trusted internal callers that need DDL
    /// (`views.rs`) use `query` directly and are not subject to this.
    ///
    /// Returns the SQL and the row limit the server imposed, if any: then one
    /// extra row is requested so a cut result can be told from one that fit.
    /// Every error is a [`QueryRejected`](crate::query::QueryRejected).
    pub fn prepare_public_sql(
        sql: &str,
        signatures: &[&str],
        limit: i64,
    ) -> Result<(String, Option<i64>)> {
        Self::filter_public_sql(sql, signatures, limit)
            .map_err(crate::query::QueryRejected::from_filter)
    }

    fn filter_public_sql(
        sql: &str,
        signatures: &[&str],
        limit: i64,
    ) -> Result<(String, Option<i64>)> {
        reject_ambiguous_lexing(sql, SqlEngine::ClickHouse)?;
        let sql = Self::wrap_signatures(sql, signatures)?;
        validate_query_with_cap(&sql, HARD_LIMIT_CLICKHOUSE)?;
        let (sql, imposed) = enforce_limit_probe(&sql, limit, HARD_LIMIT_CLICKHOUSE);
        let sql = normalize_hex_literals_clickhouse(&sql);
        recheck_rewritten_sql(&sql, SqlEngine::ClickHouse, HARD_LIMIT_CLICKHOUSE)?;
        Ok((sql, imposed))
    }

    /// Public `/query` entry point: validated + capped, then executed.
    /// `timeout_ms`, when the caller set one, becomes ClickHouse's own
    /// `max_execution_time`; without it the query is not time-limited, as before.
    pub async fn query_public(
        &self,
        sql: &str,
        signatures: &[&str],
        limit: i64,
        timeout_ms: Option<u64>,
    ) -> Result<QueryResult> {
        let (sql, imposed) = Self::prepare_public_sql(sql, signatures, limit)?;
        // Defense in depth: even if SQL validation is bypassed, run the public
        // query under ClickHouse readonly mode so it cannot INSERT/DDL/write.
        let mut result = self.run(&sql, Access::Public { timeout_ms }).await?;
        if let Some(n) = imposed
            && result.rows.len() as i64 > n
        {
            result.rows.truncate(n as usize);
            result.row_count = result.rows.len();
            result.truncated = true;
        }
        Ok(result)
    }

    /// Trusted entry point (no validation, no cap) for internal callers such as
    /// `views.rs`, which issue DDL. NOT for user-supplied SQL — use
    /// `query_public`.
    pub async fn query(&self, sql: &str, signatures: &[&str]) -> Result<QueryResult> {
        let sql = Self::wrap_signatures(sql, signatures)?;
        self.run(&sql, Access::Trusted).await
    }

    /// Execute already-prepared SQL, failing over across instances on
    /// connection errors. ClickHouse query errors (syntax, missing table) are
    /// returned immediately. Hex-literal case folding (here for trusted SQL, in
    /// `prepare_public_sql` for public SQL) matters for every CH statement: columns are lowercase
    /// 0x-strings compared case-sensitively, so a checksummed literal would
    /// silently match nothing. It is a no-op on DDL.
    async fn run(&self, sql: &str, access: Access) -> Result<QueryResult> {
        // Public SQL arrives final from `prepare_public_sql`, which folds it and
        // checks the folded text; rewriting it again here would run text that
        // check never saw.
        let sql = match access {
            Access::Public { .. } => sql.to_string(),
            Access::Trusted => normalize_hex_literals_clickhouse(sql),
        };

        let start = std::time::Instant::now();
        let n = self.instances.len();
        let starting = self.active.load(Ordering::Relaxed);

        for attempt in 0..n {
            let idx = (starting + attempt) % n;
            let inst = &self.instances[idx];

            match self.try_query(inst, &sql, start, access).await {
                Ok(result) => {
                    if attempt > 0 {
                        self.active.store(idx, Ordering::Relaxed);
                        warn!(
                            url = %inst.url,
                            database = %self.database,
                            "ClickHouse failed over to instance {}",
                            idx
                        );
                    }
                    return Ok(result);
                }
                Err(e) if e.is::<ClickHouseUnreachable>() && attempt + 1 < n => {
                    error!(
                        url = %inst.url,
                        error = %e,
                        database = %self.database,
                        "ClickHouse instance unreachable, trying next"
                    );
                }
                Err(e) => return Err(e),
            }
        }

        Err(ClickHouseUnreachable("no instances configured".to_string()).into())
    }

    async fn try_query(
        &self,
        inst: &Instance,
        sql: &str,
        start: std::time::Instant,
        access: Access,
    ) -> Result<QueryResult> {
        let url = build_query_url(&inst.url, &self.database, access);

        let creds = match access {
            Access::Public { .. } => &inst.public,
            Access::Trusted => &inst.main,
        };
        let mut req = inst.http_client.post(&url).body(sql.to_string());
        if let Some(ref user) = creds.user {
            req = req.header("X-ClickHouse-User", user);
        }
        if let Some(ref password) = creds.password {
            req = req.header("X-ClickHouse-Key", password);
        }
        // The client has no timeout of its own, so a send error is transport:
        // refused, reset, DNS.
        let resp = req
            .send()
            .await
            .map_err(|e| ClickHouseUnreachable(e.to_string()))?;
        let status = resp.status();
        let code = resp
            .headers()
            .get("x-clickhouse-exception-code")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let json_response = resp
            .text()
            .await
            .map_err(|e| anyhow!("Failed to read response: {e}"))?;

        // ClickHouse answers its timeouts with 408 (TIMEOUT_EXCEEDED and kin).
        if status == reqwest::StatusCode::REQUEST_TIMEOUT {
            return Err(crate::service::QueryTimeout.into());
        }
        if !status.is_success() {
            return Err(clickhouse_error(
                &exception_text(&json_response),
                code.as_deref(),
                access,
            ));
        }

        if json_response.trim().is_empty() {
            return Ok(QueryResult {
                columns: vec![],
                rows: vec![],
                row_count: 0,
                engine: Some("clickhouse".to_string()),
                query_time_ms: Some(start.elapsed().as_secs_f64() * 1000.0),
                truncated: false,
            });
        }

        let parsed: serde_json::Value = serde_json::from_str(&json_response)
            .map_err(|e| anyhow!("Failed to parse ClickHouse JSON response: {e}"))?;
        // An error after rows were already sent arrives as a 200 whose JSON ends
        // with `exception`; the rows before it are not a result.
        if let Some(exception) = parsed.get("exception").and_then(|e| e.as_str()) {
            return Err(clickhouse_error(exception, code.as_deref(), access));
        }

        let meta = parsed.get("meta").and_then(|m| m.as_array());
        let data = parsed.get("data").and_then(|d| d.as_array());

        let columns: Vec<String> = meta
            .map(|m| {
                m.iter()
                    .filter_map(|col| col.get("name").and_then(|n| n.as_str()).map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let rows: Vec<Vec<serde_json::Value>> = data
            .map(|d| {
                d.iter()
                    .map(|row| {
                        columns
                            .iter()
                            .map(|col| row.get(col).cloned().unwrap_or(serde_json::Value::Null))
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default();

        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let row_count = rows.len();

        Ok(QueryResult {
            columns,
            rows,
            row_count,
            engine: Some("clickhouse".to_string()),
            query_time_ms: Some(elapsed_ms),
            truncated: false,
        })
    }

    /// Return the URL of the currently active instance (for observability).
    pub fn active_url(&self) -> &str {
        let idx = self.active.load(Ordering::Relaxed);
        &self.instances[idx].url
    }

    /// Return the number of configured instances.
    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }
}

/// Every ClickHouse instance failed with a connection error.
#[derive(Debug, thiserror::Error)]
#[error("ClickHouse unreachable: {0}")]
pub struct ClickHouseUnreachable(pub String);

/// How a statement runs: trusted internal DDL, or a public `/query` (read-only,
/// time-limited when the caller asked for a limit).
#[derive(Clone, Copy, Debug)]
enum Access {
    Trusted,
    Public { timeout_ms: Option<u64> },
}

/// The exception text of an error body: the `exception` field when the body is
/// JSON, else the body itself.
fn exception_text(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v.get("exception").and_then(|e| e.as_str()).map(str::to_owned))
        .unwrap_or_else(|| body.trim().to_string())
}

/// Read the code from the response header or the start of the exception, never
/// from words elsewhere in it, which can quote the SQL. 159 is TIMEOUT_EXCEEDED.
/// For a public query, ACCESS_DENIED (497), UNKNOWN_TABLE (60),
/// UNKNOWN_DATABASE (81) and DATABASE_ACCESS_DENIED (291) all read the same, so
/// the text can't tell which tables or databases exist.
fn clickhouse_error(exception: &str, code: Option<&str>, access: Access) -> anyhow::Error {
    let code = code.map(str::to_owned).or_else(|| {
        let rest = exception.trim_start().strip_prefix("Code: ")?;
        Some(rest.split('.').next()?.to_owned())
    });
    match (code.as_deref(), access) {
        (Some("159"), _) => crate::service::QueryTimeout.into(),
        (Some("497" | "60" | "81" | "291"), Access::Public { .. }) => {
            anyhow!(crate::service::NOT_READABLE)
        }
        _ => anyhow!("ClickHouse query failed: {exception}"),
    }
}

/// Build the ClickHouse HTTP query URL. For public (`readonly`) queries we send
/// `readonly=2`, which makes ClickHouse reject any INSERT/DDL/write — defense in
/// depth behind SQL validation — while still permitting the `default_format`
/// setting we pass (`readonly=1` would reject that). The trusted internal path
/// (e.g. `views.rs` DDL) passes `readonly=false` and is unrestricted.
///
/// Public queries also wait for the whole result before sending it
/// (`wait_end_of_query=1`), so a failure part-way can't look like a short
/// result, and carry the caller's `timeout_ms`, if any, as `max_execution_time`
/// in seconds to the millisecond. readonly=2 allows both settings.
fn build_query_url(base_url: &str, database: &str, access: Access) -> String {
    let mut url = format!(
        "{}/?database={}&default_format=JSON",
        base_url.trim_end_matches('/'),
        database
    );
    if let Access::Public { timeout_ms } = access {
        url.push_str("&readonly=2&wait_end_of_query=1");
        if let Some(ms) = timeout_ms {
            url.push_str(&format!("&max_execution_time={}.{:03}", ms / 1000, ms % 1000));
        }
    }
    url
}

/// Query result from ClickHouse.
#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    /// See `service::QueryResult::truncated`.
    pub truncated: bool,
    pub row_count: usize,
    pub engine: Option<String>,
    pub query_time_ms: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_query_url_is_readonly() {
        // The public /query path must run under readonly=2 so a validation
        // bypass still cannot write/DDL (the 2026-10-22 /views abuse).
        let u = build_query_url("http://clickhouse:8123", "tidx_38833", Access::Public { timeout_ms: Some(5000) });
        assert!(u.contains("readonly=2"), "public URL not readonly: {u}");
        assert!(u.contains("database=tidx_38833"));
        assert!(u.contains("default_format=JSON"));
    }

    /// The caller's timeout_ms reaches ClickHouse as max_execution_time, in
    /// seconds with millisecond precision; before, it was ignored on ClickHouse.
    #[test]
    fn public_query_url_carries_the_callers_timeout() {
        for (ms, secs) in [(5000, "5.000"), (5001, "5.001"), (200, "0.200"), (30000, "30.000")] {
            let u = build_query_url("http://clickhouse:8123", "tidx_38833", Access::Public { timeout_ms: Some(ms) });
            assert!(u.ends_with(&format!("max_execution_time={secs}")), "{ms} ms: {u}");
        }
        let unlimited = build_query_url("http://clickhouse:8123", "tidx_38833", Access::Public { timeout_ms: None });
        assert!(!unlimited.contains("max_execution_time"), "{unlimited}");
        let trusted = build_query_url("http://clickhouse:8123", "tidx_38833", Access::Trusted);
        assert!(!trusted.contains("max_execution_time"), "{trusted}");
    }

    #[test]
    fn trusted_query_url_is_not_readonly() {
        // The trusted internal path issues DDL (views.rs); it must NOT be
        // readonly. Also check trailing-slash normalization.
        let u = build_query_url("http://clickhouse:8123/", "tidx_38833", Access::Trusted);
        assert!(
            !u.contains("readonly"),
            "trusted URL must not be readonly: {u}"
        );
        assert!(u.starts_with("http://clickhouse:8123/?"));
    }

    #[test]
    fn only_code_159_is_a_timeout() {
        let timeout = clickhouse_error(
            "Code: 159. DB::Exception: Timeout exceeded: elapsed 5 seconds",
            None,
            Access::Trusted,
        );
        assert!(timeout.is::<crate::service::QueryTimeout>());
        let by_header = clickhouse_error("whatever", Some("159"), Access::Trusted);
        assert!(by_header.is::<crate::service::QueryTimeout>());
        let quoted = clickhouse_error(
            "Code: 60. DB::Exception: Table Timeout_exceeded doesn't exist",
            Some("60"),
            Access::Trusted,
        );
        assert!(!quoted.is::<crate::service::QueryTimeout>());
        assert!(quoted.to_string().contains("Code: 60"), "{quoted}");
    }

    #[test]
    fn test_engine_single_instance() {
        let config = ClickHouseConfig {
            enabled: true,
            url: "http://clickhouse-1:8123".to_string(),
            failover_urls: vec![],
            database: None,
            ..Default::default()
        };

        let engine = ClickHouseEngine::new(&config, 4217).unwrap();
        assert_eq!(engine.instance_count(), 1);
        assert_eq!(engine.active_url(), "http://clickhouse-1:8123");
    }

    #[test]
    fn test_engine_multiple_instances() {
        let config = ClickHouseConfig {
            enabled: true,
            url: "http://clickhouse-1:8123".to_string(),
            failover_urls: vec!["http://clickhouse-2:8123".to_string()],
            database: None,
            ..Default::default()
        };

        let engine = ClickHouseEngine::new(&config, 4217).unwrap();
        assert_eq!(engine.instance_count(), 2);
        assert_eq!(engine.active_url(), "http://clickhouse-1:8123");
    }

    #[test]
    fn test_engine_database_override() {
        let config = ClickHouseConfig {
            enabled: true,
            url: "http://clickhouse-1:8123".to_string(),
            failover_urls: vec![],
            database: Some("custom_db".to_string()),
            ..Default::default()
        };

        let engine = ClickHouseEngine::new(&config, 4217).unwrap();
        assert_eq!(engine.database(), "custom_db");
    }

    #[test]
    fn test_engine_database_default() {
        let config = ClickHouseConfig {
            enabled: true,
            url: "http://clickhouse-1:8123".to_string(),
            failover_urls: vec![],
            database: None,
            ..Default::default()
        };

        let engine = ClickHouseEngine::new(&config, 4217).unwrap();
        assert_eq!(engine.database(), "tidx_4217");
    }

    // ---- prepare_public_sql: the public /query policy pipeline, no I/O ----
    //
    // The ClickHouse path previously ran NO validator: `engine=clickhouse`
    // could read `system.tables` (verified on prod 2026-09-11) while the same
    // query was rejected on Postgres. These pin the closed gap and the cap.

    use crate::query::HARD_LIMIT_CLICKHOUSE;
    const SIG: &str = "Transfer(address,address,uint256)";

    #[test]
    fn public_sql_rejects_non_allowlisted_table() {
        let err = ClickHouseEngine::prepare_public_sql(
            "SELECT name FROM system.tables",
            &[],
            100,
        )
        .expect_err("system.tables must be rejected on the CH public path");
        assert!(err.to_string().contains("not allowed"), "got: {err}");
    }

    #[test]
    fn public_sql_rejects_non_select() {
        assert!(ClickHouseEngine::prepare_public_sql("DROP TABLE logs", &[], 100).is_err());
        assert!(ClickHouseEngine::prepare_public_sql("SELECT 1; DROP TABLE logs", &[], 100).is_err());
    }

    // ClickHouse reads `\'` inside '...' as an escaped quote; the validator's
    // parser does not, so the two would disagree on where the string ends.
    #[test]
    fn public_sql_rejects_backslashes_and_hash_comments() {
        // Both parse cleanly with GenericDialect, so only the lexing guard stops them.
        for sql in [
            r"SELECT num FROM blocks WHERE hash = 'a\b'",
            r"SELECT num FROM blocks WHERE hash = 'a\\'",
        ] {
            assert!(
                ClickHouseEngine::prepare_public_sql(sql, &[], 100).is_err(),
                "must reject: {sql}"
            );
        }
    }

    #[test]
    fn public_sql_appends_caller_page_size_when_no_limit() {
        // One row more than the page size: a 251st row means the page was cut.
        let sql = ClickHouseEngine::prepare_public_sql("SELECT num FROM blocks", &[], 250).unwrap();
        assert_eq!(
            sql,
            ("SELECT num FROM blocks LIMIT 251".to_string(), Some(250))
        );
    }

    /// Over the CH cap is rejected LOUDLY by the validator (not silently
    /// clamped — a quiet truncation is the class of bug the dev flagged), and
    /// the message names the ClickHouse cap, not Postgres's.
    #[test]
    fn public_sql_rejects_limit_over_ch_cap_loudly() {
        let err = ClickHouseEngine::prepare_public_sql(
            "SELECT num FROM blocks LIMIT 999999",
            &[],
            HARD_LIMIT_CLICKHOUSE,
        )
        .expect_err("over-cap LIMIT must be rejected");
        assert!(
            err.to_string().contains(&format!("exceeds maximum ({HARD_LIMIT_CLICKHOUSE})")),
            "must cite the CH cap; got: {err}"
        );
    }

    /// The regression guard for making the validator engine-aware: a LIMIT
    /// between Postgres's 10 000 and ClickHouse's 50 000 must be ACCEPTED on
    /// CH and left intact. Before, the CH path would have applied the PG cap.
    #[test]
    fn public_sql_accepts_limit_between_pg_and_ch_caps() {
        let sql = ClickHouseEngine::prepare_public_sql("SELECT num FROM blocks LIMIT 20000", &[], 100)
            .expect("20000 is within the CH cap and must validate");
        assert_eq!(
            sql,
            ("SELECT num FROM blocks LIMIT 20000".to_string(), None)
        );
    }

    /// The generated CH CTE uses unhex/reinterpretAsUInt256/reinterpretAsInt256;
    /// they must be allowlisted or `?signature=` dies on ClickHouse the moment
    /// the validator is applied. This is the test that catches a missing one.
    #[test]
    fn public_sql_accepts_signature_cte_and_caps_outer_query() {
        let (sql, _) = ClickHouseEngine::prepare_public_sql("SELECT * FROM Transfer", &[SIG], 100)
            .expect("the CH signature CTE must pass the allowlist validator");
        assert!(sql.starts_with("WITH "), "CTE wrapped; got: {sql}");
        assert!(
            sql.ends_with("LIMIT 101"),
            "outer query capped (+1 probe); got: {sql}"
        );
    }

    #[test]
    fn public_sql_signature_with_pushdown_filter_validates() {
        let (sql, _) = ClickHouseEngine::prepare_public_sql(
            "SELECT count(*) FROM Transfer WHERE \"to\" = '0xC281cb25715EA8e46c9B916F22aE7c0F55b014d7'",
            &[SIG],
            100,
        )
        .expect("pushdown-rewritten signature query must validate");
        assert!(sql.contains("LIMIT 101"), "got: {sql}");
    }

    // ---- how public query failures come back ----
    //
    // Before `wait_end_of_query=1`, a query that ran past max_execution_time
    // after ClickHouse had started streaming came back as HTTP 200 with the
    // rows produced so far (verified on 24.8, 2026-11-22). Errors are typed so
    // the API never has to read the caller's SQL back out of an error message.

    /// Answers every request with `status` and `body`; reports each request's
    /// first line (method + URL).
    async fn spawn_canned(
        status: &'static str,
        body: String,
    ) -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (tx, body) = (tx.clone(), body.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = sock.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let head = String::from_utf8_lossy(&buf);
                    // Callers that don't look at requests drop the receiver.
                    let _ = tx.send(head.lines().next().unwrap_or_default().to_string());
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                });
            }
        });
        (format!("http://{addr}"), rx)
    }

    fn engine_at(url: &str) -> ClickHouseEngine {
        let config = ClickHouseConfig {
            enabled: true,
            url: url.to_string(),
            failover_urls: vec![],
            database: None,
            ..Default::default()
        };
        ClickHouseEngine::new(&config, 38833).unwrap()
    }

    const TIMEOUT_EXCEPTION: &str =
        "Code: 159. DB::Exception: Timeout exceeded: elapsed 0.5 seconds, maximum: 0.5. (TIMEOUT_EXCEEDED)";

    #[tokio::test]
    async fn timeout_status_is_a_typed_timeout() {
        let body = serde_json::json!({"meta": [], "data": [], "exception": TIMEOUT_EXCEPTION}).to_string();
        let (url, _) = spawn_canned("408 Request Timeout", body).await;
        let err = engine_at(&url)
            .query_public("SELECT num FROM blocks", &[], 10, Some(500))
            .await
            .expect_err("a timeout is an error");
        assert!(err.downcast_ref::<crate::service::QueryTimeout>().is_some(), "{err:#}");
    }

    /// Production ClickHouse 26.8 answered a max_execution_time stop with 408.
    #[tokio::test]
    async fn any_408_is_a_typed_timeout() {
        let (url, _) = spawn_canned("408 Request Time-out", "Code: 209. DB::NetException: Timeout".to_string()).await;
        let err = engine_at(&url)
            .query_public("SELECT num FROM blocks", &[], 10, Some(500))
            .await
            .expect_err("a 408 is an error");
        assert!(err.downcast_ref::<crate::service::QueryTimeout>().is_some(), "{err:#}");
    }

    #[tokio::test]
    async fn exception_after_partial_rows_is_an_error_not_a_result() {
        let body = serde_json::json!({
            "meta": [{"name": "num", "type": "Int64"}],
            "data": [{"num": "1"}, {"num": "2"}],
            "exception": TIMEOUT_EXCEPTION,
        })
        .to_string();
        let (url, _) = spawn_canned("200 OK", body).await;
        let err = engine_at(&url)
            .query_public("SELECT num FROM blocks", &[], 10, Some(500))
            .await
            .expect_err("partial rows must not come back as a result");
        assert!(err.downcast_ref::<crate::service::QueryTimeout>().is_some(), "{err:#}");
    }

    #[tokio::test]
    async fn other_errors_keep_their_text_even_when_it_quotes_timeout_words() {
        let exception = "Code: 47. DB::Exception: Unknown expression identifier `TIMEOUT_EXCEEDED` \
                         in scope SELECT `Timeout exceeded` FROM blocks. (UNKNOWN_IDENTIFIER)";
        let body = serde_json::json!({"exception": exception}).to_string();
        let (url, _) = spawn_canned("404 Not Found", body).await;
        let err = engine_at(&url)
            .query_public("SELECT num FROM blocks", &[], 10, None)
            .await
            .expect_err("an unknown identifier is an error");
        assert!(err.downcast_ref::<crate::service::QueryTimeout>().is_none(), "{err:#}");
        assert!(format!("{err:#}").contains("Code: 47"), "{err:#}");
    }

    /// "Not enough privileges" vs "doesn't exist" would tell a public caller
    /// which tables and databases exist (2026-12-09 incident), so both read
    /// the same. Trusted callers still see ClickHouse's text.
    #[tokio::test]
    async fn denied_and_missing_objects_read_the_same_to_the_public() {
        let exceptions = [
            "Code: 497. DB::Exception: tidx_query: Not enough privileges. To execute this query, it's necessary \
             to have the grant SELECT(name) ON system.tables. (ACCESS_DENIED)",
            "Code: 60. DB::Exception: Unknown table expression identifier 'secret_table' in scope \
             SELECT * FROM secret_table. (UNKNOWN_TABLE)",
            "Code: 81. DB::Exception: Database secret_db does not exist. (UNKNOWN_DATABASE)",
            "Code: 291. DB::Exception: Database secret_db is not accessible. (DATABASE_ACCESS_DENIED)",
        ];
        for exception in exceptions {
            let body = serde_json::json!({"exception": exception}).to_string();
            let (url, _) = spawn_canned("404 Not Found", body).await;
            let engine = engine_at(&url);

            let public = engine
                .query_public("SELECT num FROM blocks", &[], 10, None)
                .await
                .expect_err("an error")
                .to_string();
            assert_eq!(public, crate::service::NOT_READABLE, "{exception}");

            let trusted = engine
                .query("SELECT 1", &[])
                .await
                .expect_err("an error")
                .to_string();
            assert!(
                trusted.contains(exception),
                "trusted callers keep the text: {trusted}"
            );
        }
    }

    #[tokio::test]
    async fn unreachable_clickhouse_is_typed() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let err = engine_at(&format!("http://127.0.0.1:{port}"))
            .query_public("SELECT num FROM blocks", &[], 10, None)
            .await
            .expect_err("nothing listens there");
        assert!(err.downcast_ref::<ClickHouseUnreachable>().is_some(), "{err:#}");
    }

    #[tokio::test]
    async fn public_queries_wait_for_the_whole_result_and_carry_only_a_requested_limit() {
        let (url, mut requests) = spawn_canned("200 OK", r#"{"meta":[],"data":[]}"#.to_string()).await;
        let engine = engine_at(&url);

        engine.query_public("SELECT num FROM blocks", &[], 10, None).await.unwrap();
        let line = requests.recv().await.unwrap();
        assert!(line.contains("readonly=2") && line.contains("wait_end_of_query=1"), "{line}");
        assert!(!line.contains("max_execution_time"), "no timeout_ms, no ClickHouse limit: {line}");

        engine.query_public("SELECT num FROM blocks", &[], 10, Some(250)).await.unwrap();
        let line = requests.recv().await.unwrap();
        assert!(line.contains("max_execution_time=0.250"), "sub-second limits stay exact: {line}");

        engine.query("SELECT 1", &[]).await.unwrap();
        let line = requests.recv().await.unwrap();
        assert!(!line.contains("readonly") && !line.contains("max_execution_time"), "trusted path: {line}");
    }

    // ---- which ClickHouse user each path authenticates as ----

    /// Minimal HTTP server: answers every request with an empty JSON result and
    /// reports the `X-ClickHouse-User` header it carried (None if absent).
    async fn spawn_user_recorder() -> (String, tokio::sync::mpsc::UnboundedReceiver<Option<String>>)
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = sock.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let head = String::from_utf8_lossy(&buf).to_lowercase();
                    let user = head
                        .lines()
                        .find_map(|l| l.strip_prefix("x-clickhouse-user:"))
                        .map(|v| v.trim().to_string());
                    tx.send(user).unwrap();
                    let body = r#"{"meta":[],"data":[]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    sock.write_all(resp.as_bytes()).await.unwrap();
                });
            }
        });
        (format!("http://{addr}"), rx)
    }

    // 2026-11-06: public /query reached url()/remote() and system tables because
    // it ran as the same all-powerful user as tidx's own writes.
    #[tokio::test]
    async fn public_queries_authenticate_as_query_user() {
        let (url, mut users) = spawn_user_recorder().await;
        let config = ClickHouseConfig {
            enabled: true,
            url,
            user: Some("tidx".to_string()),
            query_user: Some("tidx_query".to_string()),
            ..Default::default()
        };
        let engine = ClickHouseEngine::new(&config, 38833).unwrap();

        engine.query_public("SELECT num FROM blocks", &[], 10, None).await.unwrap();
        assert_eq!(users.recv().await.unwrap().as_deref(), Some("tidx_query"));

        engine.query("SELECT 1", &[]).await.unwrap();
        assert_eq!(users.recv().await.unwrap().as_deref(), Some("tidx"));
    }

    #[tokio::test]
    async fn public_queries_fall_back_to_main_user_without_query_user() {
        let (url, mut users) = spawn_user_recorder().await;
        let config = ClickHouseConfig {
            enabled: true,
            url,
            user: Some("tidx".to_string()),
            ..Default::default()
        };
        let engine = ClickHouseEngine::new(&config, 38833).unwrap();

        engine.query_public("SELECT num FROM blocks", &[], 10, None).await.unwrap();
        assert_eq!(users.recv().await.unwrap().as_deref(), Some("tidx"));
    }
}
