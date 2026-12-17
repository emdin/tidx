mod explorer;
mod explorer_api;
mod explorer_queries;
mod query_keys;
mod rate_limit;
mod tables;
mod views;

pub use tables::tables_metadata;

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use tokio::sync::RwLock;

use axum::{
    Json, Router,
    extract::{ConnectInfo, Extension, Path, Query, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware,
    response::{
        IntoResponse, Response, Sse,
        sse::{Event as SseEvent, KeepAlive, KeepAliveStream},
    },
    routing::{get, post, put},
};
use chrono::Utc;
use futures::Stream;
use serde::{Deserialize, Serialize};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

use crate::broadcast::Broadcaster;
use crate::clickhouse::ClickHouseEngine;
use crate::config::HttpConfig;
use crate::db::Pool;
use crate::service::{QueryOptions, QueryResult, SyncStatus};
use crate::sync::fetcher::RpcClient;
use rate_limit::RateLimiter;

pub type SharedPools = Arc<RwLock<HashMap<u64, Pool>>>;
pub type SharedClickHouseEngines = Arc<RwLock<HashMap<u64, Arc<ClickHouseEngine>>>>;
pub type SharedRpcClients = Arc<RwLock<HashMap<u64, Arc<RpcClient>>>>;

/// Per-chain ClickHouse configuration.
#[derive(Clone, Debug, Default)]
pub struct ChainClickHouseConfig {
    pub enabled: bool,
    pub url: String,
    pub failover_urls: Vec<String>,
}

pub type SharedClickHouseConfigs = Arc<RwLock<HashMap<u64, ChainClickHouseConfig>>>;

#[derive(Clone)]
pub struct AppState {
    /// Map of chain_id -> pool (hot-reloadable)
    pub pools: SharedPools,
    /// Map of chain_id -> pool that runs public `/query` SQL. Kept apart from
    /// `pools` and reset before each reuse (`db::create_public_query_pool`).
    pub query_pools: SharedPools,
    /// Map of chain_id -> writable pool for admin/explorer metadata operations.
    pub write_pools: SharedPools,
    /// Map of chain_id -> RPC client (hot-reloadable)
    pub rpc_clients: SharedRpcClients,
    /// Default chain_id (first chain)
    pub default_chain_id: u64,
    pub broadcaster: Arc<Broadcaster>,
    /// Per-chain ClickHouse configuration (hot-reloadable)
    pub clickhouse_configs: SharedClickHouseConfigs,
    /// ClickHouse engines for OLAP queries (per chain)
    pub clickhouse_engines: SharedClickHouseEngines,
    /// Parsed trusted CIDRs for admin operations
    pub trusted_cidrs: Arc<Vec<(IpAddr, u8)>>,
    /// Public Kaspa explorer base URL used for L1 provenance links.
    pub kaspa_explorer_base_url: String,
    /// Per-client limit on `/query`; `None` when not configured.
    pub query_limiter: Option<Arc<RateLimiter>>,
    /// Per-client allowance for `/query` requests the SQL filter refuses.
    pub rejected_limiter: Option<Arc<RateLimiter>>,
    /// Shared secret the admin endpoints require on top of the IP check.
    pub admin_token: AdminToken,
    /// API keys `/query` accepts; `None` when no key file is configured.
    pub query_keys: Option<Arc<query_keys::QueryKeys>>,
    /// Per-chain `Indexed`, refreshed at most every `FRESHNESS_TTL`.
    pub freshness: Freshness,
}

pub type Freshness = Arc<FreshnessCache>;

/// `Indexed` per chain, refreshed at most every `FRESHNESS_TTL`, plus when each
/// head last changed value.
#[derive(Default)]
pub struct FreshnessCache {
    entries: std::sync::Mutex<HashMap<u64, FreshnessEntry>>,
    /// One refresh at a time; concurrent requests wait for it instead of each
    /// taking a pool connection for the same reads.
    refresh: tokio::sync::Mutex<()>,
}

#[derive(Clone, Default)]
struct FreshnessEntry {
    fetched_at: Option<std::time::Instant>,
    indexed: Indexed,
    /// (value, first seen at) for the chain, Postgres and ClickHouse heads.
    since: [Option<(i64, std::time::Instant)>; 3],
}

/// `/query` callers may raise `timeout_ms` up to this.
pub const MAX_TIMEOUT_MS: u64 = 30_000;
/// Postgres `timeout_ms` when the caller sets none. ClickHouse has no default:
/// it was never time-limited, and long aggregations rely on that.
const DEFAULT_TIMEOUT_MS: u64 = 5_000;

const FRESHNESS_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// How fresh each engine is, in every `/query` response. After the 2026-10-18
/// reboot the ClickHouse sink was off for 4.5 days and no response showed it.
///
/// Staleness is how long a head has kept the same value, as seen from this API
/// (0 the first time it is seen). `sync_state.updated_at` can't serve: every
/// sync_state writer bumps it, including while the head is stuck.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Indexed {
    /// Newest chain block the indexer has seen.
    pub chain_head: Option<i64>,
    pub chain_head_unchanged_secs: Option<u64>,
    /// Newest block in Postgres.
    pub postgres_head: Option<i64>,
    pub postgres_head_unchanged_secs: Option<u64>,
    /// Postgres has every block up to here.
    pub postgres_contiguous: Option<i64>,
    /// Newest block in ClickHouse; null without ClickHouse, when it is empty
    /// or when it can't be read.
    pub clickhouse_head: Option<i64>,
    pub clickhouse_head_unchanged_secs: Option<u64>,
}

impl AppState {
    /// Cached for a few seconds; anything unreadable is left null rather than
    /// failing the query it accompanies.
    pub async fn indexed(&self, chain_id: u64) -> Indexed {
        let cached = |cache: &FreshnessCache| {
            cache
                .entries
                .lock()
                .unwrap()
                .get(&chain_id)
                .filter(|e| e.fetched_at.is_some_and(|t| t.elapsed() < FRESHNESS_TTL))
                .map(|e| e.indexed.clone())
        };
        if let Some(ix) = cached(&self.freshness) {
            return ix;
        }
        let _refreshing = self.freshness.refresh.lock().await;
        if let Some(ix) = cached(&self.freshness) {
            return ix;
        }

        const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
        let pg = async {
            let pool = self.get_pool(Some(chain_id)).await?;
            let read = async {
                let conn = pool.get().await?;
                let row = conn
                    .query_opt(
                        "SELECT head_num, tip_num, synced_num FROM sync_state WHERE chain_id = $1",
                        &[&(chain_id as i64)],
                    )
                    .await?;
                anyhow::Ok(row)
            };
            let row = tokio::time::timeout(READ_TIMEOUT, read)
                .await
                .ok()?
                .ok()??;
            Some((
                row.get::<_, i64>(0),
                row.get::<_, i64>(1),
                row.get::<_, i64>(2),
            ))
        };
        let ch = async {
            let ch = self.get_clickhouse(Some(chain_id)).await?;
            let sql = "SELECT max(num) FROM blocks HAVING count() > 0";
            let r = tokio::time::timeout(READ_TIMEOUT, ch.query(sql, &[]))
                .await
                .ok()?
                .ok()?;
            // The compatibility profile returns 64-bit integers as strings.
            r.rows.first().and_then(|row| row.first()).and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
        };
        let (pg, ch) = tokio::join!(pg, ch);

        let now = std::time::Instant::now();
        let mut entries = self.freshness.entries.lock().unwrap();
        let entry = entries.entry(chain_id).or_default();
        let mut unchanged = |i: usize, v: Option<i64>| -> Option<u64> {
            let v = v?;
            match entry.since[i] {
                Some((seen, at)) if seen == v => Some(now.duration_since(at).as_secs()),
                _ => {
                    entry.since[i] = Some((v, now));
                    Some(0)
                }
            }
        };
        let ix = Indexed {
            chain_head: pg.map(|r| r.0),
            chain_head_unchanged_secs: unchanged(0, pg.map(|r| r.0)),
            postgres_head: pg.map(|r| r.1),
            postgres_head_unchanged_secs: unchanged(1, pg.map(|r| r.1)),
            postgres_contiguous: pg.map(|r| r.2),
            clickhouse_head: ch,
            clickhouse_head_unchanged_secs: unchanged(2, ch),
        };
        entry.fetched_at = Some(now);
        entry.indexed = ix.clone();
        ix
    }
}

/// Admin endpoints trust the effective client IP, and every container on
/// the internal Docker network is inside `trusted_cidrs`. On 2026-11-06 a
/// ClickHouse `url()` call reached `POST tidx:8080/views` from in there. A
/// shared secret limits admin calls to the callers that were given it.
#[derive(Clone)]
pub enum AdminToken {
    /// `admin_token_env` not configured: the IP check alone decides.
    NotRequired,
    Required(Arc<str>),
    /// Configured, but the variable is unset or empty: deny every admin call.
    Missing,
}

impl AdminToken {
    pub fn from_config(http_config: &HttpConfig) -> Self {
        Self::resolve(http_config, |var| std::env::var(var).ok())
    }

    fn resolve(http_config: &HttpConfig, env: impl Fn(&str) -> Option<String>) -> Self {
        let Some(var) = &http_config.admin_token_env else {
            return Self::NotRequired;
        };
        match env(var) {
            Some(token) if !token.is_empty() => Self::Required(token.into()),
            _ => {
                tracing::error!(
                    env = %var,
                    "admin_token_env is set but the variable is empty or unset; denying all admin requests"
                );
                Self::Missing
            }
        }
    }

    fn accepts(&self, headers: &HeaderMap) -> bool {
        match self {
            Self::NotRequired => true,
            Self::Missing => false,
            Self::Required(expected) => headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .is_some_and(|(_, got)| digests_equal(got.trim(), expected)),
        }
    }
}

/// Compares SHA3 digests in constant time, so neither the content nor the
/// length of the token shows up in response timing.
fn digests_equal(a: &str, b: &str) -> bool {
    use sha3::{Digest, Sha3_256};
    let (a, b) = (Sha3_256::digest(a), Sha3_256::digest(b));
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

impl AppState {
    async fn get_pool(&self, chain_id: Option<u64>) -> Option<Pool> {
        let id = chain_id.unwrap_or(self.default_chain_id);
        self.pools.read().await.get(&id).cloned()
    }

    async fn get_query_pool(&self, chain_id: Option<u64>) -> Option<Pool> {
        let id = chain_id.unwrap_or(self.default_chain_id);
        self.query_pools.read().await.get(&id).cloned()
    }

    async fn get_write_pool(&self, chain_id: Option<u64>) -> Option<Pool> {
        let id = chain_id.unwrap_or(self.default_chain_id);
        self.write_pools.read().await.get(&id).cloned()
    }

    async fn get_rpc(&self, chain_id: Option<u64>) -> Option<Arc<RpcClient>> {
        let id = chain_id.unwrap_or(self.default_chain_id);
        self.rpc_clients.read().await.get(&id).cloned()
    }

    async fn get_clickhouse(&self, chain_id: Option<u64>) -> Option<Arc<ClickHouseEngine>> {
        let id = chain_id.unwrap_or(self.default_chain_id);
        self.clickhouse_engines.read().await.get(&id).cloned()
    }

    /// Check if an IP address is in the trusted CIDRs.
    /// When no CIDRs are configured, only loopback peers are trusted.
    pub fn is_trusted_ip(&self, addr: &SocketAddr) -> bool {
        self.is_trusted_cidr(addr.ip())
    }

    /// Core predicate: is `ip` within a configured trusted CIDR? With no CIDRs
    /// configured, only loopback is trusted.
    fn is_trusted_cidr(&self, ip: IpAddr) -> bool {
        if self.trusted_cidrs.is_empty() {
            return ip.is_loopback();
        }
        self.trusted_cidrs
            .iter()
            .any(|(network, prefix)| ip_in_cidr(&ip, network, *prefix))
    }

    /// The effective client IP for a trust decision, accounting for the
    /// in-cluster reverse proxy (Caddy). For public traffic the TCP peer is
    /// ALWAYS the proxy, so trusting the peer alone made every internet client
    /// "trusted" (the /views abuse of 2026-10-22). Rule:
    ///   - If the direct peer is NOT one of our trusted networks, it is a real
    ///     external client connecting directly — ignore its X-Forwarded-For
    ///     entirely (it is attacker-controlled) and use the peer.
    ///   - If the peer IS trusted (the proxy, or an internal caller), walk
    ///     X-Forwarded-For right-to-left and return the first hop that is not
    ///     itself a trusted proxy. Caddy appends the real client to the right,
    ///     so a spoofed left-hand entry cannot grant trust.
    pub fn effective_client_ip(&self, peer: IpAddr, forwarded_for: Option<&str>) -> IpAddr {
        if !self.is_trusted_cidr(peer) {
            return peer;
        }
        if let Some(xff) = forwarded_for {
            for hop in xff.split(',').rev() {
                if let Ok(ip) = hop.trim().parse::<IpAddr>() {
                    if !self.is_trusted_cidr(ip) {
                        return ip;
                    }
                }
            }
        }
        peer
    }

    /// Trust decision for privileged endpoints. Evaluates the EFFECTIVE client
    /// IP (see [`effective_client_ip`]) rather than the TCP peer, so a request
    /// proxied through Caddy is judged by the real originating client, and,
    /// when configured, requires the admin token as well.
    pub fn is_trusted_request(&self, peer: &SocketAddr, headers: &HeaderMap) -> bool {
        self.is_trusted_cidr(self.client_ip(peer.ip(), headers))
            && self.admin_token.accepts(headers)
    }

    fn client_ip(&self, peer: IpAddr, headers: &HeaderMap) -> IpAddr {
        let xff = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok());
        self.effective_client_ip(peer, xff)
    }
}

/// Parse CIDR strings into (network, prefix_len) tuples
/// A bare address is a single host (/32 or /128). Unparseable entries are
/// dropped with a warning.
pub fn parse_cidrs(cidrs: &[String]) -> Vec<(IpAddr, u8)> {
    cidrs
        .iter()
        .filter_map(|cidr| {
            let parsed = parse_cidr(cidr);
            if parsed.is_none() {
                tracing::warn!(entry = %cidr, "ignoring unparseable CIDR");
            }
            parsed
        })
        .collect()
}

fn parse_cidr(cidr: &str) -> Option<(IpAddr, u8)> {
    let (ip, prefix) = match cidr.split_once('/') {
        Some((ip, prefix)) => (ip.parse::<IpAddr>().ok()?, Some(prefix.parse::<u8>().ok()?)),
        None => (cidr.parse::<IpAddr>().ok()?, None),
    };
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let prefix = prefix.unwrap_or(max);
    (prefix <= max).then_some((ip, prefix))
}

/// Check if an IP is within a CIDR range
fn ip_in_cidr(ip: &IpAddr, network: &IpAddr, prefix_len: u8) -> bool {
    match (ip, network) {
        (IpAddr::V4(ip), IpAddr::V4(net)) => {
            if prefix_len > 32 {
                return false;
            }
            let mask = if prefix_len == 0 {
                0
            } else {
                u32::MAX << (32 - prefix_len)
            };
            (u32::from(*ip) & mask) == (u32::from(*net) & mask)
        }
        (IpAddr::V6(ip), IpAddr::V6(net)) => {
            if prefix_len > 128 {
                return false;
            }
            let ip_bits = u128::from(*ip);
            let net_bits = u128::from(*net);
            let mask = if prefix_len == 0 {
                0
            } else {
                u128::MAX << (128 - prefix_len)
            };
            (ip_bits & mask) == (net_bits & mask)
        }
        _ => false,
    }
}

pub fn router(
    pools: HashMap<u64, Pool>,
    default_chain_id: u64,
    broadcaster: Arc<Broadcaster>,
) -> Router<()> {
    router_with_options(
        pools,
        HashMap::new(),
        HashMap::new(),
        default_chain_id,
        broadcaster,
        HashMap::new(),
        &HttpConfig::default(),
    )
}

pub fn router_with_options(
    pools: HashMap<u64, Pool>,
    write_pools: HashMap<u64, Pool>,
    rpc_clients: HashMap<u64, Arc<RpcClient>>,
    default_chain_id: u64,
    broadcaster: Arc<Broadcaster>,
    clickhouse_configs: HashMap<u64, ChainClickHouseConfig>,
    http_config: &HttpConfig,
) -> Router<()> {
    let trusted_cidrs = Arc::new(parse_cidrs(&http_config.trusted_cidrs));

    // `tidx up` uses `router_shared` with a separate public-query pool; this
    // constructor (tests, embedding) runs /query on the pools it is given.
    let state = AppState {
        query_limiter: query_limiter(http_config),
        rejected_limiter: rejected_limiter(http_config),
        admin_token: AdminToken::from_config(http_config),
        query_keys: query_keys(http_config),
        query_pools: Arc::new(RwLock::new(pools.clone())),
        pools: Arc::new(RwLock::new(pools)),
        write_pools: Arc::new(RwLock::new(write_pools)),
        rpc_clients: Arc::new(RwLock::new(rpc_clients)),
        default_chain_id,
        broadcaster,
        clickhouse_configs: Arc::new(RwLock::new(clickhouse_configs)),
        clickhouse_engines: Arc::new(RwLock::new(HashMap::new())),
        trusted_cidrs,
        kaspa_explorer_base_url: http_config.kaspa_explorer_base_url.clone(),
        freshness: Freshness::default(),
    };

    build_router(state)
}

pub fn router_shared(
    pools: SharedPools,
    query_pools: SharedPools,
    write_pools: SharedPools,
    rpc_clients: SharedRpcClients,
    default_chain_id: u64,
    broadcaster: Arc<Broadcaster>,
    clickhouse_configs: SharedClickHouseConfigs,
    clickhouse_engines: SharedClickHouseEngines,
    http_config: &HttpConfig,
) -> Router<()> {
    let trusted_cidrs = Arc::new(parse_cidrs(&http_config.trusted_cidrs));
    let kaspa_explorer_base_url = http_config.kaspa_explorer_base_url.clone();

    let state = AppState {
        query_limiter: query_limiter(http_config),
        rejected_limiter: rejected_limiter(http_config),
        admin_token: AdminToken::from_config(http_config),
        query_keys: query_keys(http_config),
        pools,
        query_pools,
        write_pools,
        rpc_clients,
        default_chain_id,
        broadcaster,
        clickhouse_configs,
        clickhouse_engines,
        trusted_cidrs,
        kaspa_explorer_base_url,
        freshness: Freshness::default(),
    };

    build_router(state)
}

fn query_keys(http_config: &HttpConfig) -> Option<Arc<query_keys::QueryKeys>> {
    http_config
        .query_keys_file
        .as_ref()
        .map(|path| Arc::new(query_keys::QueryKeys::new(path)))
}

fn rejected_limiter(http_config: &HttpConfig) -> Option<Arc<RateLimiter>> {
    (http_config.query_rejected_limit_per_hour > 0).then(|| {
        Arc::new(RateLimiter::per_hour(
            http_config.query_rejected_limit_per_hour,
            http_config.query_rejected_limit_burst,
            parse_cidrs(&http_config.query_rate_limit_exempt),
        ))
    })
}

fn query_limiter(http_config: &HttpConfig) -> Option<Arc<RateLimiter>> {
    (http_config.query_rate_limit_per_minute > 0).then(|| {
        Arc::new(RateLimiter::new(
            http_config.query_rate_limit_per_minute,
            http_config.query_rate_limit_burst,
            parse_cidrs(&http_config.query_rate_limit_exempt),
        ))
    })
}

fn build_router(state: AppState) -> Router<()> {
    let cors = CorsLayer::new()
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION])
        .allow_origin(tower_http::cors::Any);

    Router::new()
        .route("/txs", get(explorer::index))
        .route("/explore", get(explorer::index))
        .route("/explore/assets/app.js", get(explorer::app_js))
        .route("/explore/assets/styles.css", get(explorer::styles_css))
        .route("/explore/assets/favicon.svg", get(explorer::favicon_svg))
        .route("/explore/assets/logo.png", get(explorer::logo_png))
        .route(
            "/explore/api/admin/capabilities",
            get(explorer_api::admin_capabilities),
        )
        .route("/explore/api/q/{name}", get(handle_explorer_query))
        .route("/explore/api/search", get(explorer_api::search))
        .route("/explore/api/contracts", get(explorer_api::contracts))
        .route("/explore/api/tokens", get(explorer_api::tokens))
        .route(
            "/explore/api/address/{address}/inspect",
            get(explorer_api::inspect_address),
        )
        .route(
            "/explore/api/address/{address}/portfolio",
            get(explorer_api::address_portfolio),
        )
        .route(
            "/explore/api/address/{address}/refresh",
            post(explorer_api::refresh_address_metadata),
        )
        .route(
            "/explore/api/labels/{address}",
            put(explorer_api::upsert_label),
        )
        .route(
            "/explore/api/token/{address}/holders",
            get(explorer_api::token_holders),
        )
        .route(
            "/explore/api/token/{address}/transfers",
            get(explorer_api::token_transfers),
        )
        .route(
            "/explore/api/token/{address}/approvals",
            get(explorer_api::token_approvals),
        )
        .route(
            "/explore/api/contract/{address}/methods",
            get(explorer_api::contract_methods),
        )
        .route(
            "/explore/api/contract/{address}/verification",
            get(explorer_api::contract_verification),
        )
        .route(
            "/explore/api/contract/{address}/verify",
            post(explorer_api::verify_contract),
        )
        .route(
            "/explore/api/contract/{address}/read",
            post(explorer_api::read_contract),
        )
        .route(
            "/explore/api/receipt/{hash}/decode",
            get(explorer_api::decode_receipt),
        )
        .route("/explore/{*path}", get(explorer::index))
        .route("/health", get(handle_health))
        .route("/status", get(handle_status))
        .route("/status/kaspa-coverage", get(handle_kaspa_coverage))
        .route("/tables", get(tables::handle_tables))
        .route("/query", get(handle_query).post(handle_query_post))
        .route("/views", get(views::list_views).post(views::create_view))
        .route(
            "/views/{name}",
            get(views::get_view).delete(views::delete_view),
        )
        .layer(middleware::map_response(apply_security_headers))
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn apply_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        header::HeaderValue::from_static("same-origin"),
    );
    response
}

async fn handle_health() -> &'static str {
    "OK"
}

#[derive(Serialize)]
struct StatusResponse {
    ok: bool,
    version: &'static str,
    rev: &'static str,
    chains: Vec<SyncStatus>,
}

const VERSION: &str = env!("CARGO_PKG_VERSION");
const GIT_REV: &str = if let Some(rev) = option_env!("GIT_REV") {
    rev
} else {
    "dev"
};

async fn handle_status(State(state): State<AppState>) -> Result<Json<StatusResponse>, ApiError> {
    let mut all_chains = Vec::new();
    let pools = state.pools.read().await;
    for (chain_id, pool) in pools.iter() {
        let chains = crate::service::get_all_status(pool).await.map_err(|e| {
            ApiError::QueryError(format!("Failed to load status for chain {chain_id}: {e}"))
        })?;
        if chains.is_empty() {
            all_chains.push(empty_status(*chain_id));
        } else {
            all_chains.extend(chains);
        }
    }
    all_chains.sort_by_key(|chain| chain.chain_id);

    // Populate per-table store status for each chain
    let ch_configs = state.clickhouse_configs.read().await;
    for chain in &mut all_chains {
        let chain_id = chain.chain_id as u64;

        // PostgreSQL per-table watermarks (from in-memory atomics, no table scans)
        let (pg_blocks, pg_txs, pg_logs, pg_receipts) =
            crate::metrics::get_sink_watermarks("postgres");
        let (pg_bc, pg_tc, pg_lc, pg_rc) = crate::metrics::get_sink_row_counts("postgres");
        if pg_blocks.is_some() || pg_txs.is_some() || pg_logs.is_some() || pg_receipts.is_some() {
            chain.postgres = Some(crate::service::StoreStatus {
                blocks: pg_blocks,
                txs: pg_txs,
                logs: pg_logs,
                receipts: pg_receipts,
                rate: crate::metrics::get_sink_block_rate("postgres"),
                blocks_count: Some(pg_bc),
                txs_count: Some(pg_tc),
                logs_count: Some(pg_lc),
                receipts_count: Some(pg_rc),
            });
        }

        // ClickHouse per-table watermarks (from in-memory atomics, no table scans)
        if ch_configs.get(&chain_id).is_some_and(|c| c.enabled) {
            let (ch_blocks, ch_txs, ch_logs, ch_receipts) =
                crate::metrics::get_sink_watermarks("clickhouse");
            let (ch_bc, ch_tc, ch_lc, ch_rc) = crate::metrics::get_sink_row_counts("clickhouse");
            if ch_blocks.is_some() || ch_txs.is_some() || ch_logs.is_some() || ch_receipts.is_some()
            {
                chain.clickhouse = Some(crate::service::StoreStatus {
                    blocks: ch_blocks,
                    txs: ch_txs,
                    logs: ch_logs,
                    receipts: ch_receipts,
                    rate: crate::metrics::get_sink_block_rate("clickhouse"),
                    blocks_count: Some(ch_bc),
                    txs_count: Some(ch_tc),
                    logs_count: Some(ch_lc),
                    receipts_count: Some(ch_rc),
                });
            }
        }
    }

    Ok(Json(StatusResponse {
        ok: true,
        version: VERSION,
        rev: GIT_REV,
        chains: all_chains,
    }))
}

/// L1-provenance coverage floor + per-month linkage/fee coverage, so
/// "since genesis" queries can fail loudly instead of silently
/// under-reporting (dev request, 2026-08-08). The underlying JOIN over
/// txs × kaspa_l2_submissions is too heavy per-request, so results are
/// cached in-process for 15 minutes; `computed_at` tells consumers how
/// fresh the numbers are.
async fn handle_kaspa_coverage(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    use std::sync::OnceLock;
    use tokio::sync::Mutex;
    static CACHE: OnceLock<Mutex<Option<(std::time::Instant, serde_json::Value)>>> =
        OnceLock::new();
    const TTL: std::time::Duration = std::time::Duration::from_secs(900);

    let cache = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cache.lock().await;
    if let Some((at, val)) = guard.as_ref() {
        if at.elapsed() < TTL {
            return Ok(Json(val.clone()));
        }
    }

    let pools = state.pools.read().await;
    let (chain_id, pool) = pools
        .iter()
        .next()
        .ok_or_else(|| ApiError::QueryError("no chains configured".into()))?;
    let mut conn = pool
        .get()
        .await
        .map_err(|e| ApiError::QueryError(format!("pool: {e}")))?;
    // Transaction so the settings below are SET LOCAL: a session-level SET
    // stayed on the pooled connection and leaked to its next borrower (the
    // pool is shared with the sync engine).
    let tx = conn
        .transaction()
        .await
        .map_err(|e| ApiError::QueryError(e.to_string()))?;

    // Serial plan: the parallel one needs more /dev/shm than the prod
    // container has (see 2026-08-04 shared-memory errors).
    //
    // statement_timeout: the pool leaves it unset (API default), but this
    // JOIN over ~5M txs × kaspa_l2_submissions measured 26s on prod
    // 2026-08-09 and grows with the chain — well past any default. Give it
    // its own generous ceiling; the 15-minute cache means we pay this at
    // most 4×/hour. Without this the endpoint returns {"ok":false,
    // "error":"db error"} once the table crosses the timeout.
    tx.batch_execute(
        "SET LOCAL max_parallel_workers_per_gather = 0; SET LOCAL statement_timeout = 120000",
    )
    .await
    .map_err(|e| ApiError::QueryError(e.to_string()))?;

    let floor = tx
        .query_one(
            "SELECT min(b.num) AS first_linked_block,
                    min(b.timestamp) AS first_linked_at
             FROM txs t
             JOIN blocks b ON b.num = t.block_num
             JOIN kaspa_l2_submissions k ON k.l2_tx_hash = t.hash",
            &[],
        )
        .await
        .map_err(|e| ApiError::QueryError(e.to_string()))?;

    let months = tx
        .query(
            "SELECT date_trunc('month', b.timestamp)::date::text AS month,
                    count(*) AS l2_txs,
                    count(k.l2_tx_hash) AS linked,
                    count(k.l1_fee_sompi) AS with_fee
             FROM txs t
             JOIN blocks b ON b.num = t.block_num
             LEFT JOIN kaspa_l2_submissions k ON k.l2_tx_hash = t.hash
             GROUP BY 1 ORDER BY 1",
            &[],
        )
        .await
        .map_err(|e| ApiError::QueryError(e.to_string()))?;
    tx.commit()
        .await
        .map_err(|e| ApiError::QueryError(e.to_string()))?;

    let monthly: Vec<serde_json::Value> = months
        .iter()
        .map(|r| {
            let total: i64 = r.get("l2_txs");
            let linked: i64 = r.get("linked");
            let with_fee: i64 = r.get("with_fee");
            serde_json::json!({
                "month": r.get::<_, String>("month"),
                "l2_txs": total,
                "linked": linked,
                "linked_pct": if total > 0 { (linked as f64 / total as f64 * 1000.0).round() / 10.0 } else { 0.0 },
                "with_fee": with_fee,
                "fee_pct": if total > 0 { (with_fee as f64 / total as f64 * 1000.0).round() / 10.0 } else { 0.0 },
            })
        })
        .collect();

    let val = serde_json::json!({
        "chain_id": chain_id,
        // Below this block there is NO L1 provenance — "since genesis"
        // consumers must treat results before this point as absent, not zero.
        "first_linked_block": floor.get::<_, Option<i64>>("first_linked_block"),
        "first_linked_at": floor.get::<_, Option<chrono::DateTime<Utc>>>("first_linked_at"),
        "monthly": monthly,
        "computed_at": Utc::now(),
        "cache_ttl_secs": TTL.as_secs(),
        "note": "linked/fee coverage by L2 block month; rows in kaspa_pending_l2_submissions (12h promotion delay) are not counted as linked",
    });
    *guard = Some((std::time::Instant::now(), val.clone()));
    Ok(Json(val))
}

fn empty_status(chain_id: u64) -> SyncStatus {
    SyncStatus {
        chain_id: chain_id as i64,
        head_num: 0,
        synced_num: 0,
        tip_num: 0,
        lag: 0,
        head_delay_blocks: None,
        gap_blocks: 0,
        gaps: Vec::new(),
        backfill_num: None,
        backfill_remaining: 0,
        sync_rate: None,
        eta_secs: None,
        updated_at: Utc::now(),
        postgres: None,
        clickhouse: None,
    }
}

#[derive(Deserialize)]
pub struct QueryParams {
    /// SQL query (SELECT only)
    sql: String,
    /// Chain ID to query (required)
    #[serde(alias = "chain_id")]
    #[serde(rename = "chainId")]
    chain_id: u64,
    /// Enable live streaming mode (SSE) - streams updates on new blocks
    #[serde(default)]
    live: bool,
    /// Query timeout in milliseconds. Postgres defaults to DEFAULT_TIMEOUT_MS;
    /// ClickHouse is only time-limited when this is set.
    #[serde(default)]
    timeout_ms: Option<u64>,
    /// Maximum rows to return
    #[serde(default = "default_limit")]
    limit: i64,
    /// Force a specific engine: "postgres" or "clickhouse"
    #[serde(default)]
    engine: Option<String>,
    /// Event signature(s) for the `?signature=` CTE helper, when supplied in a
    /// POST JSON body. Accepts a single string or an array. GET requests carry
    /// these as repeated `?signature=` query params instead (see
    /// `extract_signatures`); this field only backs the POST body path.
    #[serde(default, deserialize_with = "string_or_vec")]
    signature: Vec<String>,
}

/// Deserialize a field that may be a single string (`"Transfer(...)"`) or an
/// array of strings (`["A(...)", "B(...)"]`) into a `Vec<String>`.
fn string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

fn default_limit() -> i64 {
    crate::query::HARD_LIMIT_MAX
}

/// Extract all `signature` query params from the raw query string.
/// Supports multiple params: `?signature=Transfer(...)&signature=Approval(...)`
fn extract_signatures(query_str: Option<&str>) -> Vec<String> {
    let Some(qs) = query_str else { return vec![] };
    form_urlencoded::parse(qs.as_bytes())
        .filter(|(key, _)| key == "signature")
        .map(|(_, value)| value.into_owned())
        .collect()
}

#[derive(Serialize)]
struct QueryResponse {
    #[serde(flatten)]
    result: QueryResult,
    ok: bool,
    indexed: Indexed,
}

async fn handle_query(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Query(params): Query<QueryParams>,
) -> Response {
    let client = query_client(&state, peer, &headers);
    if let Err(refused) =
        check_query_rate(&state, client).and_then(|()| check_query_key(&state, &headers, client))
    {
        return refused.into_response();
    }
    let signatures = extract_signatures(uri.query());
    dispatch_query(state, params, signatures, client, headers).await
}

/// One of the explorer page's fixed queries (`explorer_queries`). No API key:
/// the page is public and sends no SQL of its own. Same rate limit, database
/// role and row and time limits as `/query`.
async fn handle_explorer_query(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Query(params): Query<explorer_queries::NamedParams>,
) -> Response {
    let client = query_client(&state, peer, &headers);
    if let Err(refused) = check_query_rate(&state, client) {
        return refused.into_response();
    }
    let sql = match explorer_queries::render(&name, &params) {
        Ok(sql) => sql,
        Err(e) => {
            // The page never sends these, so count them like a refused query.
            if let (Some(limiter), Some(client)) = (&state.rejected_limiter, client) {
                limiter.charge(client, std::time::Instant::now());
            }
            return ApiError::BadRequest(e.to_string()).into_response();
        }
    };
    let params = QueryParams {
        sql,
        chain_id: params.chain_id.unwrap_or(state.default_chain_id),
        live: false,
        timeout_ms: None,
        limit: default_limit(),
        engine: None,
        signature: Vec::new(),
    };
    handle_query_once(state, params, Vec::new(), client).await
}

/// POST variant of `/query`. Long SQL (joins, big `IN (...)` lists) overruns
/// URL-length limits and forces backslash/quote escaping in a GET string, so
/// consumers need a body-based path. The JSON body carries the same fields as
/// the query string; `?signature=` may still be supplied on the URL. The
/// validator and engine dispatch are identical to GET — this is purely a
/// transport alternative, not a second code path.
async fn handle_query_post(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
    Json(params): Json<QueryParams>,
) -> Response {
    let client = query_client(&state, peer, &headers);
    if let Err(refused) =
        check_query_rate(&state, client).and_then(|()| check_query_key(&state, &headers, client))
    {
        return refused.into_response();
    }
    // Signatures may arrive in the JSON body (`signature`) and/or as `?signature=`
    // URL params; merge both so a POST body signature is honored (previously it
    // was silently dropped and `FROM <EventName>` failed as "table not allowed").
    let mut signatures = extract_signatures(uri.query());
    signatures.extend_from_slice(&params.signature);
    dispatch_query(state, params, signatures, client, headers).await
}

/// The client the `/query` limits are counted against: the real caller behind
/// a trusted proxy. Without a peer address (only in tests that skip
/// ConnectInfo) there is nothing to key on, and no limit applies.
fn query_client(
    state: &AppState,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: &HeaderMap,
) -> Option<IpAddr> {
    peer.map(|Extension(ConnectInfo(peer))| state.client_ip(peer.ip(), headers))
}

/// Applies the per-client `/query` limits before the query is looked at: the
/// allowance for refused queries first, so a client that has used it up does
/// not spend its request budget on 429s, then the request rate.
fn check_query_rate(state: &AppState, client: Option<IpAddr>) -> Result<(), ApiError> {
    let Some(client) = client else {
        return Ok(());
    };
    let now = std::time::Instant::now();
    let secs = |retry: std::time::Duration| retry.as_secs_f64().ceil().max(1.0) as u64;
    if let Some(limiter) = &state.rejected_limiter {
        limiter
            .peek(client, now)
            .map_err(|retry| ApiError::TooManyRejected(secs(retry)))?;
    }
    if let Some(limiter) = &state.query_limiter {
        limiter
            .check(client, now)
            .map_err(|retry| ApiError::TooManyRequests(secs(retry)))?;
    }
    Ok(())
}

/// The API key check, after the rate limits so a flood of guesses is limited
/// like any other. A wrong key costs the client one refusal from its
/// allowance, as a refused query does.
fn check_query_key(
    state: &AppState,
    headers: &HeaderMap,
    client: Option<IpAddr>,
) -> Result<(), ApiError> {
    use query_keys::{Caller, KeyError};
    let Some(keys) = &state.query_keys else {
        return Ok(());
    };
    match keys.check(headers) {
        Ok(Caller::Key(name)) => {
            crate::metrics::record_query_caller(&name);
            Ok(())
        }
        Ok(Caller::Anonymous) => {
            crate::metrics::record_query_caller("anonymous");
            Ok(())
        }
        Err(e @ KeyError::Invalid) => {
            crate::metrics::record_query_caller("invalid_key");
            if let (Some(limiter), Some(client)) = (&state.rejected_limiter, client) {
                limiter.charge(client, std::time::Instant::now());
            }
            Err(ApiError::Unauthorized(key_error_text(e).to_string()))
        }
        Err(e @ KeyError::Required) => {
            crate::metrics::record_query_caller("no_key");
            Err(ApiError::Unauthorized(key_error_text(e).to_string()))
        }
        Err(e @ KeyError::Unavailable) => Err(ApiError::Unavailable(key_error_text(e).to_string())),
    }
}

/// A live stream outlives the request that opened it, so its key is checked
/// again before each update: revoking the key, or requiring one, ends it.
fn live_key_error(state: &AppState, headers: &HeaderMap) -> Option<&'static str> {
    let keys = state.query_keys.as_ref()?;
    keys.check(headers).err().map(key_error_text)
}

fn key_error_text(e: query_keys::KeyError) -> &'static str {
    use query_keys::KeyError;
    match e {
        KeyError::Invalid => "Invalid API key",
        KeyError::Required => "/query needs an API key: send Authorization: Bearer <key>",
        KeyError::Unavailable => "/query is temporarily unavailable",
    }
}

/// Counts a query the SQL filter refused against the client's allowance.
/// Database errors and timeouts are not refusals and cost nothing.
fn note_if_rejected(state: &AppState, client: Option<IpAddr>, e: &anyhow::Error) {
    if let (Some(limiter), Some(client)) = (&state.rejected_limiter, client) {
        if e.is::<crate::query::QueryRejected>() {
            limiter.charge(client, std::time::Instant::now());
        }
    }
}

async fn dispatch_query(
    state: AppState,
    params: QueryParams,
    signatures: Vec<String>,
    client: Option<IpAddr>,
    headers: HeaderMap,
) -> Response {
    if params.live {
        if params.engine.as_deref() == Some("clickhouse") {
            return ApiError::BadRequest(
                "engine=clickhouse is not supported with live=true (use PostgreSQL for real-time streaming)".to_string()
            ).into_response();
        }
        handle_query_live(state, params, signatures, client, headers)
            .await
            .into_response()
    } else {
        handle_query_once(state, params, signatures, client).await
    }
}

async fn handle_query_once(
    state: AppState,
    params: QueryParams,
    signatures: Vec<String>,
    client: Option<IpAddr>,
) -> Response {
    let Some(pool) = state.get_query_pool(Some(params.chain_id)).await else {
        return ApiError::BadRequest(format!("Unknown chain_id: {}", params.chain_id))
            .into_response();
    };

    // Engine-specific row cap: ClickHouse handles wider result sets, so callers
    // who explicitly opt into it via ?engine=clickhouse get HARD_LIMIT_CLICKHOUSE.
    let cap = crate::query::engine_limit_cap(params.engine.as_deref());
    let options = QueryOptions {
        timeout_ms: params
            .timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(100, MAX_TIMEOUT_MS),
        limit: params.limit.clamp(1, cap),
    };
    let clickhouse_timeout_ms = params.timeout_ms.map(|t| t.clamp(100, MAX_TIMEOUT_MS));

    let use_clickhouse = matches!(params.engine.as_deref(), Some("clickhouse"));
    let engine = if use_clickhouse {
        "clickhouse"
    } else {
        "postgres"
    };
    let sigs: Vec<&str> = signatures.iter().map(String::as_str).collect();

    let started = std::time::Instant::now();
    let result = if use_clickhouse {
        let Some(clickhouse) = state.get_clickhouse(Some(params.chain_id)).await else {
            let error = format!(
                "ClickHouse not configured for chain_id: {}",
                params.chain_id
            );
            let body = serde_json::json!({
                "ok": false, "error": error, "engine": engine,
                "indexed": state.indexed(params.chain_id).await,
            });
            return (StatusCode::BAD_REQUEST, Json(body)).into_response();
        };
        // Validated + capped public entry point (never the raw `query`, which
        // is the unvalidated DDL path used by views.rs).
        clickhouse
            .query_public(&params.sql, &sigs, options.limit, clickhouse_timeout_ms)
            .await
            .map(|r| QueryResult {
                columns: r.columns,
                rows: r.rows,
                row_count: r.row_count,
                engine: r.engine,
                query_time_ms: r.query_time_ms,
                truncated: r.truncated,
            })
    } else {
        crate::service::execute_query_postgres(&pool, &params.sql, &sigs, &options).await
    };
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let indexed = state.indexed(params.chain_id).await;

    match result {
        Ok(result) => Json(QueryResponse {
            result,
            ok: true,
            indexed,
        })
        .into_response(),
        Err(e) => {
            note_if_rejected(&state, client, &e);
            let timeout_ms = if use_clickhouse {
                clickhouse_timeout_ms
            } else {
                Some(options.timeout_ms)
            };
            let has_clickhouse = state.get_clickhouse(Some(params.chain_id)).await.is_some();
            query_failure(&e, engine, timeout_ms, has_clickhouse, elapsed_ms, indexed)
        }
    }
}

/// A failed `/query`: the database's own error text, which engine ran it, how
/// long it took, and the same freshness as a successful response. Timeouts
/// (408) and an unreachable ClickHouse (503) are recognised by error type,
/// never by error text, which can echo the caller's SQL.
fn query_failure(
    e: &anyhow::Error,
    engine: &str,
    timeout_ms: Option<u64>,
    has_clickhouse: bool,
    elapsed_ms: f64,
    indexed: Indexed,
) -> Response {
    if e.is::<crate::service::QueryTimeout>() {
        let hint = if engine == "postgres" && has_clickhouse {
            "Postgres reads every matching row, so aggregations over busy addresses or long ranges are much faster with engine=clickhouse."
        } else {
            "Narrow the block or time range, or aggregate more coarsely."
        };
        let limit = match timeout_ms {
            Some(t) => format!("timeout_ms={t}; the maximum is {MAX_TIMEOUT_MS}"),
            None => "no timeout_ms set".to_string(),
        };
        let error =
            format!("Query timed out after {elapsed_ms:.0} ms on {engine} ({limit}). {hint}");
        let body = serde_json::json!({
            "ok": false, "error": error, "engine": engine,
            "timeout_ms": timeout_ms, "elapsed_ms": elapsed_ms, "indexed": indexed,
        });
        return (StatusCode::REQUEST_TIMEOUT, Json(body)).into_response();
    }
    let status = if e.is::<crate::clickhouse::ClickHouseUnreachable>()
        || e.is::<crate::service::QueryPoolBusy>()
    {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::UNPROCESSABLE_ENTITY
    };
    let body = serde_json::json!({
        "ok": false, "error": e.to_string(), "engine": engine,
        "elapsed_ms": elapsed_ms, "indexed": indexed,
    });
    (status, Json(body)).into_response()
}

type SseStream = std::pin::Pin<Box<dyn Stream<Item = Result<SseEvent, Infallible>> + Send>>;

/// Maximum blocks to catch up in a single update (prevents query multiplication attack)
const MAX_CATCHUP_BLOCKS: u64 = 10;

async fn handle_query_live(
    state: AppState,
    params: QueryParams,
    signatures: Vec<String>,
    client: Option<IpAddr>,
    headers: HeaderMap,
) -> Sse<KeepAliveStream<SseStream>> {
    let pool = match state.get_query_pool(Some(params.chain_id)).await {
        Some(p) => p,
        None => {
            let stream: SseStream = Box::pin(async_stream::stream! {
                yield Ok(SseEvent::default()
                    .event("error")
                    .json_data(serde_json::json!({ "ok": false, "error": "Unknown chain_id" }))
                    .unwrap());
            });
            return Sse::new(stream).keep_alive(KeepAlive::default());
        }
    };

    let mut rx = state.broadcaster.subscribe();
    let sql = params.sql;
    // Live (SSE) only supports the Postgres engine, so the cap is always
    // HARD_LIMIT_MAX. Using engine_limit_cap keeps the call site uniform.
    let cap = crate::query::engine_limit_cap(params.engine.as_deref());
    let options = QueryOptions {
        timeout_ms: params
            .timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(100, MAX_TIMEOUT_MS),
        limit: params.limit.clamp(1, cap),
    };

    let chain_id = params.chain_id;
    let stream = async_stream::stream! {
        let mut last_block_num: u64 = 0;
        let sigs: Vec<&str> = signatures.iter().map(String::as_str).collect();

        // Execute initial query (live streaming uses Postgres for realtime data)
        match crate::service::execute_query_postgres(&pool, &sql, &sigs, &options).await {
            Ok(result) => {
                yield Ok(SseEvent::default()
                    .event("result")
                    .json_data(QueryResponse { result, ok: true, indexed: state.indexed(chain_id).await })
                    .unwrap());
            }
            Err(e) => {
                note_if_rejected(&state, client, &e);
                yield Ok(SseEvent::default()
                    .event("error")
                    .json_data(serde_json::json!({ "ok": false, "error": e.to_string() }))
                    .unwrap());
                return;
            }
        }

        // Get current head block
        if let Ok(statuses) = crate::service::get_all_status(&pool).await {
            if let Some(s) = statuses.first() {
                last_block_num = s.synced_num as u64;
            }
        }

        // Stream updates on each new block
        loop {
            match rx.recv().await {
                Ok(update) => {
                    if let Some(error) = live_key_error(&state, &headers) {
                        yield Ok(SseEvent::default()
                            .event("error")
                            .json_data(serde_json::json!({ "ok": false, "error": error }))
                            .unwrap());
                        return;
                    }
                    if update.block_num <= last_block_num {
                        continue;
                    }

                    let start = last_block_num + 1;
                    let end = update.block_num;

                    // Limit catch-up to prevent query multiplication DoS
                    let blocks_behind = end - start + 1;
                    if blocks_behind > MAX_CATCHUP_BLOCKS {
                        yield Ok(SseEvent::default()
                            .event("lagged")
                            .json_data(serde_json::json!({
                                "skipped": blocks_behind - MAX_CATCHUP_BLOCKS,
                                "reason": "catch-up limit exceeded"
                            }))
                            .unwrap());
                        last_block_num = end - MAX_CATCHUP_BLOCKS;
                    }

                    // Filter by each block for per-block streaming
                    let catch_up_start = last_block_num + 1;
                    for block_num in catch_up_start..=end {
                        let filtered_sql = match inject_block_filter(&sql, block_num) {
                            Ok(s) => s,
                            Err(e) => {
                                yield Ok(SseEvent::default()
                                    .event("error")
                                    .json_data(serde_json::json!({ "ok": false, "error": e.to_string() }))
                                    .unwrap());
                                return;
                            }
                        };
                        match crate::service::execute_query_postgres(&pool, &filtered_sql, &sigs, &options).await {
                            Ok(result) => {
                                yield Ok(SseEvent::default()
                                    .event("result")
                                    .json_data(QueryResponse { result, ok: true, indexed: state.indexed(chain_id).await })
                                    .unwrap());
                            }
                            Err(e) => {
                                yield Ok(SseEvent::default()
                                    .event("error")
                                    .json_data(serde_json::json!({ "ok": false, "error": e.to_string() }))
                                    .unwrap());
                            }
                        }
                    }
                    last_block_num = end;
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    yield Ok(SseEvent::default()
                        .event("lagged")
                        .json_data(serde_json::json!({ "skipped": n }))
                        .unwrap());
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    break;
                }
            }
        }
    };

    let stream: SseStream = Box::pin(stream);
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Inject a block number filter into SQL query for live streaming.
/// Transforms queries to only return data for the specific block.
/// Uses 'num' for blocks table, 'block_num' for txs/logs tables.
///
/// Uses sqlparser AST manipulation to safely add the filter condition,
/// avoiding SQL injection risks from string-based splicing.
#[doc(hidden)]
pub fn inject_block_filter(sql: &str, block_num: u64) -> Result<String, ApiError> {
    use sqlparser::ast::{BinaryOperator, Expr, Ident, SetExpr, Statement, Value};
    use sqlparser::dialect::GenericDialect;
    use sqlparser::parser::Parser;

    let dialect = GenericDialect {};
    let mut statements = Parser::parse_sql(&dialect, sql)
        .map_err(|e| ApiError::BadRequest(format!("SQL parse error: {e}")))?;

    if statements.len() != 1 {
        return Err(ApiError::BadRequest(
            "Live mode requires exactly one SQL statement".to_string(),
        ));
    }

    let stmt = &mut statements[0];
    let query = match stmt {
        Statement::Query(q) => q,
        _ => {
            return Err(ApiError::BadRequest(
                "Live mode requires a SELECT query".to_string(),
            ));
        }
    };

    let select = match query.body.as_mut() {
        SetExpr::Select(s) => s,
        _ => {
            return Err(ApiError::BadRequest(
                "Live mode requires a simple SELECT query (UNION/INTERSECT not supported)"
                    .to_string(),
            ));
        }
    };

    let table_name: String = select
        .from
        .first()
        .and_then(|twj| match &twj.relation {
            sqlparser::ast::TableFactor::Table { name, .. } => name
                .0
                .last()
                .and_then(|part| part.as_ident())
                .map(|ident| ident.value.to_lowercase()),
            _ => None,
        })
        .ok_or_else(|| {
            ApiError::BadRequest("Live mode requires a query with a FROM table clause".to_string())
        })?;

    let col_name = if table_name == "blocks" {
        "num"
    } else {
        "block_num"
    };

    let col_expr = Expr::CompoundIdentifier(vec![Ident::new(&table_name), Ident::new(col_name)]);

    let block_filter = Expr::BinaryOp {
        left: Box::new(col_expr),
        op: BinaryOperator::Eq,
        right: Box::new(Expr::Value(
            Value::Number(block_num.to_string(), false).into(),
        )),
    };

    select.selection = Some(match select.selection.take() {
        Some(existing) => Expr::BinaryOp {
            left: Box::new(Expr::Nested(Box::new(existing))),
            op: BinaryOperator::And,
            right: Box::new(block_filter),
        },
        None => block_filter,
    });

    Ok(stmt.to_string())
}

#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    Timeout,
    QueryError(String),
    #[allow(dead_code)]
    Internal(String),
    Forbidden(String),
    NotFound(String),
    /// Seconds until the client may retry.
    TooManyRequests(u64),
    /// The client used up its allowance of refused queries; seconds until it
    /// may retry.
    TooManyRejected(u64),
    /// 401 with `WWW-Authenticate: Bearer`.
    Unauthorized(String),
    Unavailable(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::BadRequest(msg) => write!(f, "{msg}"),
            ApiError::Timeout => write!(f, "Query timeout"),
            ApiError::QueryError(msg) => write!(f, "{msg}"),
            ApiError::Internal(msg) => write!(f, "{msg}"),
            ApiError::Forbidden(msg) => write!(f, "{msg}"),
            ApiError::NotFound(msg) => write!(f, "{msg}"),
            ApiError::Unauthorized(msg) => write!(f, "{msg}"),
            ApiError::Unavailable(msg) => write!(f, "{msg}"),
            ApiError::TooManyRequests(retry_after) => {
                write!(f, "Rate limit exceeded; retry in {retry_after}s")
            }
            ApiError::TooManyRejected(retry_after) => write!(
                f,
                "Too many queries from this address were refused by the SQL filter; retry in {retry_after}s"
            ),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> axum::response::Response {
        let (status, message) = match self {
            ApiError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            ApiError::Timeout => (StatusCode::REQUEST_TIMEOUT, "Query timeout".to_string()),
            ApiError::QueryError(msg) => (StatusCode::UNPROCESSABLE_ENTITY, msg),
            ApiError::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
            ApiError::Forbidden(msg) => (StatusCode::FORBIDDEN, msg),
            ApiError::NotFound(msg) => (StatusCode::NOT_FOUND, msg),
            ApiError::Unavailable(msg) => (StatusCode::SERVICE_UNAVAILABLE, msg),
            ApiError::Unauthorized(msg) => {
                let body = serde_json::json!({ "ok": false, "error": msg });
                return (
                    StatusCode::UNAUTHORIZED,
                    [(header::WWW_AUTHENTICATE, "Bearer")],
                    Json(body),
                )
                    .into_response();
            }
            ApiError::TooManyRequests(retry_after) | ApiError::TooManyRejected(retry_after) => {
                let body = serde_json::json!({
                    "ok": false,
                    "error": self.to_string()
                });
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::RETRY_AFTER, retry_after.to_string())],
                    Json(body),
                )
                    .into_response();
            }
        };

        let body = serde_json::json!({
            "ok": false,
            "error": message
        });

        (status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(trusted_cidrs: Vec<(IpAddr, u8)>) -> AppState {
        AppState {
            pools: Arc::new(RwLock::new(HashMap::new())),
            query_pools: Arc::new(RwLock::new(HashMap::new())),
            write_pools: Arc::new(RwLock::new(HashMap::new())),
            rpc_clients: Arc::new(RwLock::new(HashMap::new())),
            default_chain_id: 0,
            broadcaster: Arc::new(Broadcaster::new()),
            clickhouse_configs: Arc::new(RwLock::new(HashMap::new())),
            clickhouse_engines: Arc::new(RwLock::new(HashMap::new())),
            trusted_cidrs: Arc::new(trusted_cidrs),
            kaspa_explorer_base_url: "https://kaspa.stream".to_string(),
            freshness: Freshness::default(),
            query_limiter: None,
            rejected_limiter: None,
            admin_token: AdminToken::NotRequired,
            query_keys: None,
        }
    }

    fn with_token(token: AdminToken) -> AppState {
        AppState {
            admin_token: token,
            ..proxy_state()
        }
    }

    fn bearer(token: &str, forwarded_for: Option<&str>) -> HeaderMap {
        let mut h = forwarded_for.map(xff).unwrap_or_default();
        h.insert("authorization", format!("Bearer {token}").parse().unwrap());
        h
    }

    const IMPORTER: &str = "172.18.0.9:5000";

    #[test]
    fn required_token_rejects_internal_caller_without_it() {
        // 2026-11-06: ClickHouse url() reached POST tidx:8080/views from inside
        // the Docker network, where every container counts as trusted.
        let state = with_token(AdminToken::Required("s3cret".into()));
        assert!(!state.is_trusted_request(&IMPORTER.parse().unwrap(), &HeaderMap::new()));
    }

    #[test]
    fn required_token_accepts_internal_caller_with_it() {
        let state = with_token(AdminToken::Required("s3cret".into()));
        assert!(state.is_trusted_request(&IMPORTER.parse().unwrap(), &bearer("s3cret", None)));
    }

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        let state = with_token(AdminToken::Required("s3cret".into()));
        let peer: SocketAddr = IMPORTER.parse().unwrap();
        for value in ["bearer s3cret", "BEARER s3cret", "Bearer   s3cret"] {
            let mut h = HeaderMap::new();
            h.insert("authorization", value.parse().unwrap());
            assert!(state.is_trusted_request(&peer, &h), "{value}");
        }
    }

    #[test]
    fn wrong_or_malformed_token_is_rejected() {
        let state = with_token(AdminToken::Required("s3cret".into()));
        let peer: SocketAddr = IMPORTER.parse().unwrap();
        assert!(!state.is_trusted_request(&peer, &bearer("s3cre", None)));
        assert!(!state.is_trusted_request(&peer, &bearer("s3cret2", None)));
        assert!(!state.is_trusted_request(&peer, &bearer("", None)));
        let mut raw = HeaderMap::new();
        raw.insert("authorization", "s3cret".parse().unwrap());
        assert!(!state.is_trusted_request(&peer, &raw));
    }

    #[test]
    fn token_does_not_replace_the_ip_check() {
        // A leaked token used from the internet (through Caddy) still fails.
        let state = with_token(AdminToken::Required("s3cret".into()));
        let proxy: SocketAddr = "172.18.0.4:40000".parse().unwrap();
        assert!(!state.is_trusted_request(&proxy, &bearer("s3cret", Some("203.0.113.7"))));
    }

    #[test]
    fn configured_but_unset_token_denies_every_admin_call() {
        let state = with_token(AdminToken::Missing);
        let peer: SocketAddr = IMPORTER.parse().unwrap();
        assert!(!state.is_trusted_request(&peer, &HeaderMap::new()));
        assert!(!state.is_trusted_request(&peer, &bearer("", None)));
        assert!(!state.is_trusted_request(&peer, &bearer("anything", None)));
    }

    #[test]
    fn admin_token_resolves_from_the_configured_env_var() {
        let env = |var: &str| match var {
            "SET" => Some("s3cret".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let cfg = |var: Option<&str>| HttpConfig {
            admin_token_env: var.map(str::to_string),
            ..HttpConfig::default()
        };
        assert!(matches!(
            AdminToken::resolve(&cfg(None), env),
            AdminToken::NotRequired
        ));
        assert!(matches!(
            AdminToken::resolve(&cfg(Some("SET")), env),
            AdminToken::Required(t) if &*t == "s3cret"
        ));
        for var in ["EMPTY", "UNSET"] {
            assert!(
                matches!(
                    AdminToken::resolve(&cfg(Some(var)), env),
                    AdminToken::Missing
                ),
                "{var}"
            );
        }
    }

    fn xff(value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", value.parse().unwrap());
        h
    }

    // trusted = the internal networks where Caddy and internal callers live.
    fn proxy_state() -> AppState {
        test_state(parse_cidrs(&[
            "172.16.0.0/12".to_string(),
            "100.64.0.0/10".to_string(),
        ]))
    }

    #[test]
    fn external_client_via_proxy_is_not_trusted() {
        // The 2026-10-22 bug: Caddy (172.18.x) forwards a public client; the
        // peer is the proxy, but the real client (XFF right-most) is external.
        let state = proxy_state();
        let proxy: SocketAddr = "172.18.0.10:40000".parse().unwrap();
        assert!(!state.is_trusted_request(&proxy, &xff("203.0.113.7")));
    }

    #[test]
    fn spoofed_xff_through_proxy_is_not_trusted() {
        // Attacker sends a trusted-looking left-hand entry; Caddy appends the
        // real client on the right, which is what we must judge.
        let state = proxy_state();
        let proxy: SocketAddr = "172.18.0.10:40000".parse().unwrap();
        assert!(!state.is_trusted_request(&proxy, &xff("10.0.0.5, 203.0.113.7")));
    }

    #[test]
    fn direct_external_peer_xff_is_ignored() {
        // A direct (non-proxy) connection: its XFF is attacker-controlled and
        // must never be honored.
        let state = proxy_state();
        let attacker: SocketAddr = "203.0.113.7:50000".parse().unwrap();
        assert!(!state.is_trusted_request(&attacker, &xff("10.0.0.5")));
    }

    #[test]
    fn internal_client_via_proxy_is_trusted() {
        // e.g. the operator over tailscale (100.64/10) reaching tidx via Caddy.
        let state = proxy_state();
        let proxy: SocketAddr = "172.18.0.10:40000".parse().unwrap();
        assert!(state.is_trusted_request(&proxy, &xff("100.64.1.2")));
    }

    #[test]
    fn direct_internal_peer_without_xff_is_trusted() {
        let state = proxy_state();
        let internal: SocketAddr = "172.18.0.5:5000".parse().unwrap();
        assert!(state.is_trusted_request(&internal, &HeaderMap::new()));
    }

    #[test]
    fn loopback_default_config_still_trusted() {
        let state = test_state(Vec::new());
        let lo: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert!(state.is_trusted_request(&lo, &HeaderMap::new()));
        let ext: SocketAddr = "203.0.113.7:8080".parse().unwrap();
        assert!(!state.is_trusted_request(&ext, &xff("127.0.0.1")));
    }

    #[test]
    fn test_parse_cidrs() {
        let cidrs = vec![
            "100.64.0.0/10".to_string(),
            "10.0.0.0/8".to_string(),
            "192.168.1.0/24".to_string(),
        ];
        let parsed = parse_cidrs(&cidrs);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0], ("100.64.0.0".parse().unwrap(), 10));
        assert_eq!(parsed[1], ("10.0.0.0".parse().unwrap(), 8));
        assert_eq!(parsed[2], ("192.168.1.0".parse().unwrap(), 24));
    }

    #[test]
    fn test_parse_cidrs_invalid() {
        let cidrs = vec![
            "invalid".to_string(),
            "100.64.0.0/abc".to_string(), // Invalid prefix
            "10.0.0.0/33".to_string(),    // Prefix out of range
            "::1/129".to_string(),
        ];
        let parsed = parse_cidrs(&cidrs);
        assert_eq!(parsed.len(), 0);
    }

    #[test]
    fn bare_ip_parses_as_a_single_host() {
        // Review of #45: `query_rate_limit_exempt = ["159.195.144.236"]` was
        // silently dropped, so the exemption never applied.
        let parsed = parse_cidrs(&["159.195.144.236".to_string(), "2001:db8::5".to_string()]);
        assert_eq!(
            parsed,
            vec![
                ("159.195.144.236".parse().unwrap(), 32),
                ("2001:db8::5".parse().unwrap(), 128)
            ]
        );
    }

    #[test]
    fn test_ip_in_cidr_v4() {
        let network: IpAddr = "100.64.0.0".parse().unwrap();

        // Inside 100.64.0.0/10
        assert!(ip_in_cidr(&"100.64.0.1".parse().unwrap(), &network, 10));
        assert!(ip_in_cidr(&"100.100.50.25".parse().unwrap(), &network, 10));
        assert!(ip_in_cidr(
            &"100.127.255.255".parse().unwrap(),
            &network,
            10
        ));

        // Outside 100.64.0.0/10
        assert!(!ip_in_cidr(&"100.0.0.1".parse().unwrap(), &network, 10));
        assert!(!ip_in_cidr(&"100.128.0.0".parse().unwrap(), &network, 10));
        assert!(!ip_in_cidr(&"192.168.1.1".parse().unwrap(), &network, 10));
    }

    #[test]
    fn test_ip_in_cidr_v6() {
        let network: IpAddr = "fd7a:115c:a1e0::".parse().unwrap();

        // Inside fd7a:115c:a1e0::/48
        assert!(ip_in_cidr(
            &"fd7a:115c:a1e0::1".parse().unwrap(),
            &network,
            48
        ));
        assert!(ip_in_cidr(
            &"fd7a:115c:a1e0:ffff::1".parse().unwrap(),
            &network,
            48
        ));

        // Outside fd7a:115c:a1e0::/48
        assert!(!ip_in_cidr(
            &"fd7a:115c:a1e1::1".parse().unwrap(),
            &network,
            48
        ));
        assert!(!ip_in_cidr(&"2001:db8::1".parse().unwrap(), &network, 48));
    }

    #[test]
    fn trusted_ip_defaults_to_loopback_only() {
        let state = test_state(Vec::new());

        assert!(state.is_trusted_ip(&"127.0.0.1:8080".parse().unwrap()));
        assert!(state.is_trusted_ip(&"[::1]:8080".parse().unwrap()));
        assert!(!state.is_trusted_ip(&"10.0.0.5:8080".parse().unwrap()));
    }

    #[test]
    fn trusted_ip_honors_configured_cidrs() {
        let state = test_state(parse_cidrs(&["10.0.0.0/8".to_string()]));

        assert!(state.is_trusted_ip(&"10.1.2.3:8080".parse().unwrap()));
        assert!(!state.is_trusted_ip(&"192.168.1.20:8080".parse().unwrap()));
    }
}
