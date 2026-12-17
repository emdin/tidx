mod watcher;

pub use watcher::{ConfigWatcher, NewChainEvent, SharedHttpConfig};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// HTTP API settings
    #[serde(default)]
    pub http: HttpConfig,

    /// Prometheus metrics settings
    #[serde(default)]
    pub prometheus: PrometheusConfig,

    /// Chains to index
    pub chains: Vec<ChainConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpConfig {
    /// Enable HTTP API (default: true)
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// HTTP API port (default: 8080)
    #[serde(default = "default_http_port")]
    pub port: u16,

    /// Bind address (default: 0.0.0.0)
    #[serde(default = "default_bind")]
    pub bind: String,

    /// Trusted CIDRs for admin operations (e.g., `100.64.0.0/10` for Tailscale)
    #[serde(default)]
    pub trusted_cidrs: Vec<String>,

    /// Public Kaspa explorer base URL used for L1 provenance links.
    #[serde(default = "default_kaspa_explorer_base_url")]
    pub kaspa_explorer_base_url: String,

    /// Per-client limit on `/query`, in requests per minute (0 = no limit).
    /// The client is the real caller behind a trusted proxy (X-Forwarded-For).
    #[serde(default)]
    pub query_rate_limit_per_minute: u32,

    /// Requests a client may send at once before the per-minute rate applies
    /// (0 = same as `query_rate_limit_per_minute`).
    #[serde(default)]
    pub query_rate_limit_burst: u32,

    /// Client CIDRs that are never rate-limited, e.g. this host's own public
    /// address when co-located consumers reach `/query` through the proxy.
    #[serde(default)]
    pub query_rate_limit_exempt: Vec<String>,

    /// Per-client allowance for `/query` requests the SQL filter refuses, in
    /// refusals per hour (0 = no limit). A client that has used it up gets 429
    /// on every `/query` until one refusal's worth has refilled, so working
    /// out what the filter lets through by trial and error is slow and shows
    /// up as 429s. Queries that pass the filter never count, whatever the
    /// database then says. Shares `query_rate_limit_exempt`.
    #[serde(default)]
    pub query_rejected_limit_per_hour: u32,

    /// Refusals a client may collect at once before the hourly rate applies
    /// (0 = same as `query_rejected_limit_per_hour`).
    #[serde(default)]
    pub query_rejected_limit_burst: u32,

    /// Name of an env var holding a shared secret. When set, admin endpoints
    /// (POST/DELETE /views, explorer verify/label/refresh) also require
    /// `Authorization: Bearer <secret>` on top of the trusted-IP check. If the
    /// variable is unset or empty, every admin call is denied.
    #[serde(default)]
    pub admin_token_env: Option<String>,

    /// TOML file listing the API keys `/query` accepts, by SHA-256 hash, and
    /// whether a key is `required`. Re-read on every `/query` request, so
    /// keys can be added, revoked or required without a restart. A request
    /// with an `Authorization` header must carry a listed key. When the file
    /// can't be read or has a mistake, the last good list stays in force; if
    /// there never was one, `/query` answers 503.
    #[serde(default)]
    pub query_keys_file: Option<String>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: 8080,
            bind: "0.0.0.0".to_string(),
            trusted_cidrs: Vec::new(),
            kaspa_explorer_base_url: default_kaspa_explorer_base_url(),
            query_rate_limit_per_minute: 0,
            query_rate_limit_burst: 0,
            query_rate_limit_exempt: Vec::new(),
            query_rejected_limit_per_hour: 0,
            query_rejected_limit_burst: 0,
            admin_token_env: None,
            query_keys_file: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrometheusConfig {
    /// Enable Prometheus metrics (default: true)
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Metrics port (default: 9090)
    #[serde(default = "default_metrics_port")]
    pub port: u16,
}

impl Default for PrometheusConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: 9090,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_http_port() -> u16 {
    8080
}

fn default_bind() -> String {
    "0.0.0.0".to_string()
}

fn default_kaspa_explorer_base_url() -> String {
    "https://kaspa.stream".to_string()
}

fn default_metrics_port() -> u16 {
    9090
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChainConfig {
    /// Chain name (for display/logging)
    pub name: String,

    /// Chain ID
    pub chain_id: u64,

    /// RPC URL
    pub rpc_url: String,

    /// Optional second RPC used only when `debug_traceTransaction` fails on
    /// `rpc_url`.
    #[serde(default)]
    pub trace_fallback_rpc_url: Option<String>,

    /// Database connection URL for this chain.
    /// If `pg_password_env` is set, the password in this URL will be replaced
    /// with the value from that environment variable.
    pub pg_url: String,

    /// Environment variable name containing the PostgreSQL password.
    /// When set, the password portion of `pg_url` is replaced with this value.
    #[serde(default)]
    pub pg_password_env: Option<String>,

    /// Enable backfill to genesis (default: true)
    #[serde(default = "default_backfill")]
    pub backfill: bool,

    /// Batch size for RPC requests (default: 100)
    #[serde(default = "default_batch_size")]
    pub batch_size: u64,

    /// Minimum and initial number of newest RPC-head blocks to leave unindexed
    /// by realtime sync. Adaptive delay never goes below this confirmation
    /// floor. Zero is not allowed.
    #[serde(default = "default_head_delay_blocks")]
    pub head_delay_blocks: u64,

    /// Maximum adaptive head delay after repeated near-tip instability.
    #[serde(default = "default_max_head_delay_blocks")]
    pub max_head_delay_blocks: u64,

    /// Rolling window used to increase/decrease adaptive head delay.
    #[serde(default = "default_head_delay_window_secs")]
    pub head_delay_window_secs: u64,

    /// Number of concurrent gap-fill workers (default: 4)
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,

    /// Complete backfill before starting realtime sync (default: false)
    /// When true, syncs all gaps to genesis before following chain head.
    /// When false (default), runs realtime and backfill concurrently.
    #[serde(default)]
    pub backfill_first: bool,

    /// Trust RPC data without validating parent hashes (default: false)
    /// When true, skips reorg detection for faster sync on trusted RPCs.
    /// Use for chains with frequent shallow reorgs where RPC is authoritative.
    #[serde(default)]
    pub trust_rpc: bool,

    /// Phase 4: index internal calls (debug_traceTransaction → internal_txs).
    /// Off by default — tracing roughly doubles RPC call volume on the
    /// realtime path. Use the `backfill-traces` CLI to backfill history.
    #[serde(default)]
    pub enable_tracing: bool,

    /// Separate PostgreSQL URL for the HTTP API (e.g., a CNPG `-r` read replica).
    /// When set, the API connection pool connects to this URL instead of `pg_url`.
    /// If `api_pg_password_env` is also set, the password is injected into this URL.
    #[serde(default)]
    pub api_pg_url: Option<String>,

    /// Environment variable name containing the API PostgreSQL password.
    /// When set, replaces the password in `api_pg_url` with the env var value.
    /// Has no effect without `api_pg_url`.
    #[serde(default)]
    pub api_pg_password_env: Option<String>,

    /// ClickHouse OLAP settings (for analytical queries)
    #[serde(default)]
    pub clickhouse: Option<ClickHouseConfig>,

    /// Optional Kaspa L1 provenance sync for Igra based-rollup transactions.
    #[serde(default)]
    pub kaspa: Option<KaspaConfig>,
}

/// Configuration for Kaspa L1 provenance sync.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KaspaConfig {
    /// Enable Kaspa provenance sync.
    #[serde(default)]
    pub enabled: bool,

    /// Kaspa wRPC URL. Prefer Borsh wRPC, e.g. ws://127.0.0.1:17110.
    #[serde(default = "default_kaspa_rpc_url")]
    pub rpc_url: String,

    /// Required Igra transaction-id prefix, hex encoded.
    #[serde(default = "default_igra_txid_prefix")]
    pub txid_prefix: String,

    /// Poll interval for get_virtual_chain_from_block_v2.
    #[serde(default = "default_kaspa_poll_interval_ms")]
    pub poll_interval_ms: u64,

    /// Initial tip distance passed as min_confirmation_count.
    #[serde(default = "default_kaspa_tip_distance")]
    pub initial_tip_distance: u64,

    /// Delay before pending accepted rows are promoted to final provenance.
    #[serde(default = "default_kaspa_promotion_delay_secs")]
    pub promotion_delay_secs: u64,
}

impl Default for KaspaConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            rpc_url: default_kaspa_rpc_url(),
            txid_prefix: default_igra_txid_prefix(),
            poll_interval_ms: default_kaspa_poll_interval_ms(),
            initial_tip_distance: default_kaspa_tip_distance(),
            promotion_delay_secs: default_kaspa_promotion_delay_secs(),
        }
    }
}

fn default_kaspa_rpc_url() -> String {
    "ws://127.0.0.1:17110".to_string()
}

fn default_igra_txid_prefix() -> String {
    "97b1".to_string()
}

fn default_kaspa_poll_interval_ms() -> u64 {
    1000
}

fn default_kaspa_tip_distance() -> u64 {
    100
}

/// Reorgs only evict rows while they are pending. Sync already reads
/// `initial_tip_distance` blocks behind the virtual tip (~10 s at 10 BPS), and
/// in prod 2026-10 no reorg ever removed a pending row, so one minute keeps
/// the guard while making L2→L1 links final about as fast as the L2 engine
/// (head_delay 30 blocks ≈ 30 s). The 12 h value it replaces held every
/// link back for half a day.
fn default_kaspa_promotion_delay_secs() -> u64 {
    60
}

/// Configuration for ClickHouse OLAP engine
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClickHouseConfig {
    /// Enable ClickHouse OLAP queries (default: false)
    #[serde(default)]
    pub enabled: bool,

    /// Primary ClickHouse HTTP URL (default: http://clickhouse:8123)
    #[serde(default = "default_clickhouse_url")]
    pub url: String,

    /// Additional ClickHouse instance URLs for failover.
    /// Queries go to the primary `url`; failover instances are tried
    /// in order if the primary is unavailable.
    #[serde(default)]
    pub failover_urls: Vec<String>,

    /// Database name override (default: tidx_{chain_id})
    #[serde(default)]
    pub database: Option<String>,

    /// ClickHouse username for HTTP basic auth.
    #[serde(default)]
    pub user: Option<String>,

    /// Environment variable name containing the ClickHouse password.
    /// When set, the password is read from this env var at startup.
    #[serde(default)]
    pub password_env: Option<String>,

    /// ClickHouse user for the public `/query` path; `user` is used when unset.
    /// Give it SELECT on the chain databases only, without URL/REMOTE/FILE
    /// source grants (2026-11-06: public SQL reached url() and system tables).
    #[serde(default)]
    pub query_user: Option<String>,

    /// Environment variable holding `query_user`'s password.
    #[serde(default)]
    pub query_password_env: Option<String>,
}

impl ClickHouseConfig {
    /// Returns all URLs: primary first, then failover instances.
    pub fn all_urls(&self) -> Vec<&str> {
        let mut urls = vec![self.url.as_str()];
        urls.extend(self.failover_urls.iter().map(|u| u.as_str()));
        urls
    }

    /// Resolve the ClickHouse password from the environment variable specified by `password_env`.
    pub fn resolved_password(&self) -> Result<Option<String>> {
        resolve_env_password("password_env", self.password_env.as_deref())
    }

    /// Resolve `query_user`'s password from `query_password_env`.
    pub fn resolved_query_password(&self) -> Result<Option<String>> {
        resolve_env_password("query_password_env", self.query_password_env.as_deref())
    }
}

fn resolve_env_password(field: &str, env_var: Option<&str>) -> Result<Option<String>> {
    match env_var {
        Some(env_var) => {
            let password = std::env::var(env_var).with_context(|| {
                format!("clickhouse {field} '{env_var}' is set but environment variable not found")
            })?;
            Ok(Some(password))
        }
        None => Ok(None),
    }
}

impl Default for ClickHouseConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: "http://clickhouse:8123".to_string(),
            failover_urls: Vec::new(),
            database: None,
            user: None,
            password_env: None,
            query_user: None,
            query_password_env: None,
        }
    }
}

fn default_clickhouse_url() -> String {
    "http://clickhouse:8123".to_string()
}

fn default_backfill() -> bool {
    true
}

impl ChainConfig {
    /// Returns the PostgreSQL connection URL with password resolved from environment if configured.
    /// If `pg_password_env` is set, replaces the password in `pg_url` with the env var value.
    pub fn resolved_pg_url(&self) -> Result<String> {
        match &self.pg_password_env {
            Some(env_var) => {
                let password = std::env::var(env_var).with_context(|| {
                    format!("pg_password_env '{env_var}' is set but environment variable not found")
                })?;

                let mut url = url::Url::parse(&self.pg_url)
                    .with_context(|| format!("Invalid pg_url: {}", self.pg_url))?;

                url.set_password(Some(&password))
                    .map_err(|()| anyhow::anyhow!("Failed to set password in pg_url"))?;

                Ok(url.to_string())
            }
            None => Ok(self.pg_url.clone()),
        }
    }

    /// Returns a separate API database URL for read-only queries.
    /// Returns `None` if `api_pg_url` is not set (API uses the main pool).
    pub fn resolved_api_pg_url(&self) -> Result<Option<String>> {
        let api_url = match &self.api_pg_url {
            Some(url) => url,
            None => return Ok(None),
        };

        match &self.api_pg_password_env {
            Some(pass_env) => {
                let password = std::env::var(pass_env).with_context(|| {
                    format!(
                        "api_pg_password_env '{pass_env}' is set but environment variable not found"
                    )
                })?;
                let mut url = url::Url::parse(api_url)
                    .with_context(|| format!("Invalid api_pg_url: {api_url}"))?;
                url.set_password(Some(&password))
                    .map_err(|()| anyhow::anyhow!("Failed to set password in api_pg_url"))?;
                Ok(Some(url.to_string()))
            }
            None => Ok(Some(api_url.clone())),
        }
    }
}

fn default_batch_size() -> u64 {
    100
}

fn default_concurrency() -> usize {
    4
}

fn default_head_delay_blocks() -> u64 {
    30
}

fn default_max_head_delay_blocks() -> u64 {
    100
}

fn default_head_delay_window_secs() -> u64 {
    600
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read config file: {}", path.display()))?;

        let config: Config = toml::from_str(&content)
            .with_context(|| format!("Failed to parse config file: {}", path.display()))?;

        if config.chains.is_empty() {
            anyhow::bail!("No chains configured. Add at least one [[chains]] section.");
        }
        for chain in &config.chains {
            if chain.head_delay_blocks == 0 {
                anyhow::bail!(
                    "chain '{}' has head_delay_blocks=0; minimum confirmation delay must be >= 1",
                    chain.name
                );
            }
            if chain.max_head_delay_blocks < chain.head_delay_blocks {
                anyhow::bail!(
                    "chain '{}' has max_head_delay_blocks ({}) below head_delay_blocks ({})",
                    chain.name,
                    chain.max_head_delay_blocks,
                    chain.head_delay_blocks
                );
            }
            if chain.head_delay_window_secs == 0 {
                anyhow::bail!(
                    "chain '{}' has head_delay_window_secs=0; adaptive window must be >= 1",
                    chain.name
                );
            }
        }

        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chain_config_defaults() {
        let toml_str = r#"
            name = "test"
            chain_id = 1
            rpc_url = "http://localhost:8545"
            pg_url = "postgres://localhost/test"
        "#;

        let config: ChainConfig = toml::from_str(toml_str).unwrap();

        assert!(config.backfill);
        assert_eq!(config.batch_size, 100);
        assert_eq!(config.head_delay_blocks, 30);
        assert_eq!(config.max_head_delay_blocks, 100);
        assert_eq!(config.head_delay_window_secs, 600);
        assert_eq!(config.concurrency, 4);
        assert_eq!(config.trace_fallback_rpc_url, None);
    }

    #[test]
    fn test_trace_fallback_rpc_url_parses() {
        let config: ChainConfig = toml::from_str(
            r#"
            name = "test"
            chain_id = 1
            rpc_url = "http://localhost:8545"
            trace_fallback_rpc_url = "https://rpc.example:8545"
            pg_url = "postgres://localhost/test"
        "#,
        )
        .unwrap();
        assert_eq!(config.trace_fallback_rpc_url.as_deref(), Some("https://rpc.example:8545"));
    }

    #[test]
    fn test_full_config_with_multiple_chains() {
        let toml_str = r#"
            [http]
            enabled = true
            port = 8080
            
            [prometheus]
            enabled = true
            port = 9090
            
            [[chains]]
            name = "chain1"
            chain_id = 1
            rpc_url = "http://localhost:8545"
            pg_url = "postgres://localhost/chain1"
            
            [[chains]]
            name = "chain2"
            chain_id = 2
            rpc_url = "http://localhost:8546"
            pg_url = "postgres://localhost/chain2"
        "#;

        let config: Config = toml::from_str(toml_str).unwrap();

        assert_eq!(config.chains.len(), 2);
    }

    #[test]
    fn test_clickhouse_config_with_failover() {
        let toml_str = r#"
            name = "test"
            chain_id = 1
            rpc_url = "http://localhost:8545"
            pg_url = "postgres://localhost/test"

            [clickhouse]
            enabled = true
            url = "http://clickhouse-1:8123"
            failover_urls = ["http://clickhouse-2:8123", "http://clickhouse-3:8123"]
        "#;

        let config: ChainConfig = toml::from_str(toml_str).unwrap();
        let ch = config.clickhouse.unwrap();

        assert!(ch.enabled);
        assert_eq!(ch.url, "http://clickhouse-1:8123");
        assert_eq!(ch.failover_urls.len(), 2);
        assert_eq!(
            ch.all_urls(),
            vec![
                "http://clickhouse-1:8123",
                "http://clickhouse-2:8123",
                "http://clickhouse-3:8123",
            ]
        );
    }

    #[test]
    fn test_clickhouse_config_without_failover() {
        let toml_str = r#"
            name = "test"
            chain_id = 1
            rpc_url = "http://localhost:8545"
            pg_url = "postgres://localhost/test"

            [clickhouse]
            enabled = true
            url = "http://clickhouse:8123"
        "#;

        let config: ChainConfig = toml::from_str(toml_str).unwrap();
        let ch = config.clickhouse.unwrap();

        assert!(ch.failover_urls.is_empty());
        assert_eq!(ch.all_urls(), vec!["http://clickhouse:8123"]);
    }

    #[test]
    fn test_resolved_pg_url_without_env() {
        let config = ChainConfig {
            name: "test".to_string(),
            chain_id: 1,
            rpc_url: "http://localhost:8545".to_string(),
            trace_fallback_rpc_url: None,
            pg_url: "postgres://user:pass@localhost/db".to_string(),
            pg_password_env: None,
            backfill: true,
            batch_size: 100,
            head_delay_blocks: 30,
            max_head_delay_blocks: 100,
            head_delay_window_secs: 600,
            concurrency: 4,
            backfill_first: false,
            trust_rpc: false,
            enable_tracing: false,
            api_pg_url: None,
            api_pg_password_env: None,
            clickhouse: None,
            kaspa: None,
        };

        assert_eq!(
            config.resolved_pg_url().unwrap(),
            "postgres://user:pass@localhost/db"
        );
    }

    #[test]
    fn test_resolved_pg_url_with_env() {
        // PATH is always set, use it to test env var substitution
        let config = ChainConfig {
            name: "test".to_string(),
            chain_id: 1,
            rpc_url: "http://localhost:8545".to_string(),
            trace_fallback_rpc_url: None,
            pg_url: "postgres://user:placeholder@localhost/db".to_string(),
            pg_password_env: Some("PATH".to_string()),
            backfill: true,
            batch_size: 100,
            head_delay_blocks: 30,
            max_head_delay_blocks: 100,
            head_delay_window_secs: 600,
            concurrency: 4,
            backfill_first: false,
            trust_rpc: false,
            enable_tracing: false,
            api_pg_url: None,
            api_pg_password_env: None,
            clickhouse: None,
            kaspa: None,
        };

        let resolved = config.resolved_pg_url().unwrap();
        assert!(resolved.starts_with("postgres://user:"));
        assert!(resolved.ends_with("@localhost/db"));
        assert!(!resolved.contains("placeholder"));
    }

    #[test]
    fn test_resolved_pg_url_missing_env() {
        let config = ChainConfig {
            name: "test".to_string(),
            chain_id: 1,
            rpc_url: "http://localhost:8545".to_string(),
            trace_fallback_rpc_url: None,
            pg_url: "postgres://user:placeholder@localhost/db".to_string(),
            pg_password_env: Some("NONEXISTENT_VAR_XYZ_999".to_string()),
            backfill: true,
            batch_size: 100,
            head_delay_blocks: 30,
            max_head_delay_blocks: 100,
            head_delay_window_secs: 600,
            concurrency: 4,
            backfill_first: false,
            trust_rpc: false,
            enable_tracing: false,
            api_pg_url: None,
            api_pg_password_env: None,
            clickhouse: None,
            kaspa: None,
        };

        assert!(config.resolved_pg_url().is_err());
    }
}
