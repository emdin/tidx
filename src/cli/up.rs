use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use clap::Args as ClapArgs;
use metrics_exporter_prometheus::PrometheusBuilder;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use tidx::api::{
    self, ChainClickHouseConfig, SharedClickHouseConfigs, SharedClickHouseEngines, SharedPools,
    SharedRpcClients,
};
use tidx::broadcast::Broadcaster;
use tidx::clickhouse::ClickHouseEngine;
use tidx::config::{ChainConfig, Config, ConfigWatcher, NewChainEvent};
use tidx::db::{self, ThrottledPool};
use tidx::kaspa::clickhouse::KaspaClickHouseMirror;
use tidx::kaspa::sync::run_kaspa_provenance_sync;
use tidx::sync::ch_sink::ClickHouseSink;
use tidx::sync::engine::SyncEngine;
use tidx::sync::fetcher::RpcClient;
use tidx::sync::sink::SinkSet;

#[derive(ClapArgs)]
pub struct Args {
    /// Path to config file
    #[arg(short, long, default_value = "config.toml")]
    pub config: PathBuf,

    /// Disable config hot-reloading
    #[arg(long)]
    pub no_watch: bool,
}

use std::path::PathBuf;

pub async fn run(args: Args) -> Result<()> {
    let config = Config::load(&args.config)?;

    info!(chains = config.chains.len(), "Loaded config");

    if config.prometheus.enabled {
        let metrics_addr: SocketAddr =
            format!("{}:{}", config.http.bind, config.prometheus.port).parse()?;
        info!(addr = %metrics_addr, "Starting Prometheus metrics server");
        PrometheusBuilder::new()
            .with_http_listener(metrics_addr)
            .install()?;
    }

    let broadcaster = Arc::new(Broadcaster::new());
    let (shutdown_tx, _shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);

    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let shutdown_tx_sigterm = shutdown_tx.clone();
        tokio::spawn(async move {
            let mut sigterm =
                signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
            sigterm.recv().await;
            info!("Received SIGTERM, shutting down...");
            let _ = shutdown_tx_sigterm.send(());
        });
    }

    tokio::spawn({
        let shutdown_tx = shutdown_tx.clone();
        async move {
            tokio::signal::ctrl_c().await.ok();
            info!("Received SIGINT, shutting down...");
            let _ = shutdown_tx.send(());
        }
    });

    let pools: SharedPools = Arc::new(RwLock::new(HashMap::new()));
    let query_pools: SharedPools = Arc::new(RwLock::new(HashMap::new()));
    let write_pools: SharedPools = Arc::new(RwLock::new(HashMap::new()));
    let rpc_clients: SharedRpcClients = Arc::new(RwLock::new(HashMap::new()));
    let clickhouse_configs: SharedClickHouseConfigs = Arc::new(RwLock::new(HashMap::new()));
    let clickhouse_engines: SharedClickHouseEngines = Arc::new(RwLock::new(HashMap::new()));
    let mut default_chain_id = 0u64;

    for chain in &config.chains {
        let throttled_pool = initialize_chain(chain, Arc::clone(&clickhouse_configs)).await?;

        if default_chain_id == 0 {
            default_chain_id = chain.chain_id;
        }

        rpc_clients
            .write()
            .await
            .insert(chain.chain_id, Arc::new(RpcClient::new(&chain.rpc_url)));

        // Initialize ClickHouse if configured (for each chain)
        if let Some(ref ch_config) = chain.clickhouse {
            if ch_config.enabled {
                match ClickHouseEngine::new(ch_config, chain.chain_id) {
                    Ok(engine) => {
                        let engine = Arc::new(engine);
                        clickhouse_engines
                            .write()
                            .await
                            .insert(chain.chain_id, engine);
                        info!(chain = %chain.name, chain_id = chain.chain_id, "ClickHouse OLAP engine initialized");
                    }
                    Err(e) => {
                        error!(error = %e, chain = %chain.name, "Failed to create ClickHouse engine");
                    }
                }
            }
        }

        // Use a separate read-only API pool if API credentials are configured,
        // otherwise fall back to the shared pool.
        let api_pool = match chain.resolved_api_pg_url()? {
            Some(api_url) => {
                info!(chain = %chain.name, "Creating separate API pool with dedicated credentials");
                let pool = db::create_pool(&api_url).await?;
                warn_if_superuser(&pool, &chain.name).await;
                pool
            }
            None => throttled_pool.pool.clone(),
        };
        pools.write().await.insert(chain.chain_id, api_pool);
        query_pools
            .write()
            .await
            .insert(chain.chain_id, public_query_pool(chain).await?);
        write_pools
            .write()
            .await
            .insert(chain.chain_id, throttled_pool.pool.clone());

        spawn_sync_engine(
            chain.clone(),
            throttled_pool,
            broadcaster.clone(),
            shutdown_tx.subscribe(),
        );
    }

    let (chain_tx, mut chain_rx) = tokio::sync::mpsc::channel::<NewChainEvent>(16);

    if !args.no_watch {
        let watcher = ConfigWatcher::new(args.config.clone(), &config, chain_tx);
        watcher.start()?;

        if config.http.enabled && default_chain_id != 0 {
            let addr: SocketAddr = format!("{}:{}", config.http.bind, config.http.port).parse()?;

            let router = api::router_shared(
                Arc::clone(&pools),
                Arc::clone(&query_pools),
                Arc::clone(&write_pools),
                Arc::clone(&rpc_clients),
                default_chain_id,
                broadcaster.clone(),
                Arc::clone(&clickhouse_configs),
                Arc::clone(&clickhouse_engines),
                &config.http,
            );

            info!(addr = %addr, "Starting HTTP API server (hot-reload enabled)");

            let listener = tokio::net::TcpListener::bind(addr).await?;
            let mut shutdown_rx_api = shutdown_tx.subscribe();

            tokio::spawn(async move {
                axum::serve(
                    listener,
                    router.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx_api.recv().await;
                })
                .await
                .ok();
            });
        }

        let pools_for_watcher = Arc::clone(&pools);
        let query_pools_for_watcher = Arc::clone(&query_pools);
        let write_pools_for_watcher = Arc::clone(&write_pools);
        let rpc_clients_for_watcher = Arc::clone(&rpc_clients);
        let clickhouse_configs_for_watcher = Arc::clone(&clickhouse_configs);
        let broadcaster_for_watcher = broadcaster.clone();
        let shutdown_tx_for_watcher = shutdown_tx.clone();

        tokio::spawn(async move {
            while let Some(event) = chain_rx.recv().await {
                match initialize_chain(&event.chain, Arc::clone(&clickhouse_configs_for_watcher))
                    .await
                {
                    Ok(throttled_pool) => {
                        let api_pool = match event.chain.resolved_api_pg_url() {
                            Ok(Some(api_url)) => match db::create_pool(&api_url).await {
                                Ok(pool) => {
                                    warn_if_superuser(&pool, &event.chain.name).await;
                                    pool
                                }
                                Err(_) => throttled_pool.pool.clone(),
                            },
                            _ => throttled_pool.pool.clone(),
                        };
                        pools_for_watcher
                            .write()
                            .await
                            .insert(event.chain.chain_id, api_pool);
                        match public_query_pool(&event.chain).await {
                            Ok(pool) => {
                                query_pools_for_watcher
                                    .write()
                                    .await
                                    .insert(event.chain.chain_id, pool);
                            }
                            Err(e) => {
                                // Drop any pool from before the reload rather
                                // than keep serving on old credentials.
                                query_pools_for_watcher
                                    .write()
                                    .await
                                    .remove(&event.chain.chain_id);
                                error!(error = %e, chain = %event.chain.name, "Failed to create the public /query pool; /query answers 'Unknown chain_id' for this chain until it is fixed");
                            }
                        }
                        write_pools_for_watcher
                            .write()
                            .await
                            .insert(event.chain.chain_id, throttled_pool.pool.clone());
                        rpc_clients_for_watcher.write().await.insert(
                            event.chain.chain_id,
                            Arc::new(RpcClient::new(&event.chain.rpc_url)),
                        );

                        spawn_sync_engine(
                            event.chain,
                            throttled_pool,
                            broadcaster_for_watcher.clone(),
                            shutdown_tx_for_watcher.subscribe(),
                        );
                    }
                    Err(e) => {
                        error!(error = %e, chain = %event.chain.name, "Failed to initialize new chain");
                    }
                }
            }
        });
    } else if config.http.enabled && default_chain_id != 0 {
        let addr: SocketAddr = format!("{}:{}", config.http.bind, config.http.port).parse()?;
        let router = api::router_shared(
            Arc::clone(&pools),
            Arc::clone(&query_pools),
            Arc::clone(&write_pools),
            Arc::clone(&rpc_clients),
            default_chain_id,
            broadcaster.clone(),
            Arc::clone(&clickhouse_configs),
            Arc::clone(&clickhouse_engines),
            &config.http,
        );

        info!(addr = %addr, "Starting HTTP API server");

        let listener = tokio::net::TcpListener::bind(addr).await?;
        let mut shutdown_rx_api = shutdown_tx.subscribe();

        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx_api.recv().await;
            })
            .await
            .ok();
        });
    }

    let mut shutdown_rx = shutdown_tx.subscribe();
    let _ = shutdown_rx.recv().await;

    Ok(())
}

/// Connections for public `/query` SQL, apart from the engine's and reset
/// before each reuse (`db::create_public_query_pool`). Same credentials as the
/// API pool. 16 is twice the ~8 connections the shared pool's budget planned
/// for API queries (db/pool.rs).
async fn public_query_pool(chain: &ChainConfig) -> Result<db::Pool> {
    const SIZE: usize = 16;
    let url = match chain.resolved_api_pg_url()? {
        Some(url) => url,
        None => chain.resolved_pg_url()?,
    };
    db::create_public_query_pool(&url, SIZE).await
}

async fn initialize_chain(
    chain: &ChainConfig,
    clickhouse_configs: SharedClickHouseConfigs,
) -> Result<ThrottledPool> {
    let pg_url = chain.resolved_pg_url()?;
    info!(chain = %chain.name, "Connecting to database with throttled pool...");
    let throttled_pool = ThrottledPool::new(&pg_url).await?;

    info!(chain = %chain.name, "Running migrations...");
    db::run_migrations(&throttled_pool.pool).await?;

    // Seed in-memory watermarks and row counts from existing DB data
    // so that status display is accurate immediately after restart.
    seed_metrics_from_db(&throttled_pool.pool).await;

    // Store ClickHouse config for this chain (if enabled)
    if let Some(ref ch_config) = chain.clickhouse {
        let config = ChainClickHouseConfig {
            enabled: ch_config.enabled,
            url: ch_config.url.clone(),
            failover_urls: ch_config.failover_urls.clone(),
        };
        clickhouse_configs
            .write()
            .await
            .insert(chain.chain_id, config);
        info!(chain = %chain.name, "ClickHouse OLAP engine configured");
    }

    Ok(throttled_pool)
}

fn spawn_sync_engine(
    chain: ChainConfig,
    throttled_pool: ThrottledPool,
    broadcaster: Arc<Broadcaster>,
    shutdown_rx: tokio::sync::broadcast::Receiver<()>,
) {
    info!(
        chain = %chain.name,
        chain_id = chain.chain_id,
        rpc = %chain.rpc_url,
        backfill_limit = throttled_pool.backfill_semaphore.available_permits(),
        "Starting sync for chain (throttled pool: 16 connections, backfill limited)"
    );

    let backfill_first = chain.backfill_first;
    let trust_rpc = chain.trust_rpc;
    let enable_tracing = chain.enable_tracing;

    tokio::spawn(async move {
        // Build SinkSet with PG (always) + optional ClickHouse direct-write sink
        let mut sinks = SinkSet::new(throttled_pool.inner().clone());
        let mut kaspa_clickhouse: Option<KaspaClickHouseMirror> = None;

        if let Some(ref ch_config) = chain.clickhouse {
            if ch_config.enabled {
                let database = ch_config
                    .database
                    .clone()
                    .unwrap_or_else(|| format!("tidx_{}", chain.chain_id));

                let ch_password = match ch_config.resolved_password() {
                    Ok(p) => p,
                    Err(e) => {
                        error!(
                            error = %e,
                            chain = %chain.name,
                            "Failed to resolve ClickHouse password (continuing without CH)"
                        );
                        None
                    }
                };
                if ch_password.is_none() && ch_config.password_env.is_some() {
                    // password_env was set but resolution failed — skip CH
                } else {
                    match ClickHouseSink::new(
                        &ch_config.url,
                        &database,
                        ch_config.user.as_deref(),
                        ch_password.as_deref(),
                    ) {
                        Ok(ch_sink) => {
                            ch_sink
                                .ensure_schema_with_retry(
                                    std::time::Duration::from_secs(1),
                                    std::time::Duration::from_secs(30),
                                )
                                .await;
                            info!(
                                chain = %chain.name,
                                database = %database,
                                "ClickHouse direct-write sink enabled"
                            );
                            seed_metrics_from_clickhouse(&ch_sink).await;
                            sinks = sinks.with_clickhouse(ch_sink);
                        }
                        Err(e) => {
                            error!(
                                error = %e,
                                chain = %chain.name,
                                "Failed to create ClickHouse sink (continuing without CH)"
                            );
                        }
                    }

                    kaspa_clickhouse = Some(KaspaClickHouseMirror::new(
                        &ch_config.url,
                        &database,
                        ch_config.user.as_deref(),
                        ch_password.as_deref(),
                    ));
                }
            }
        }

        if chain.kaspa.as_ref().is_some_and(|cfg| cfg.enabled) {
            let kaspa_chain = chain.clone();
            let kaspa_pool = throttled_pool.inner().clone();
            let kaspa_shutdown_rx = shutdown_rx.resubscribe();
            let kaspa_clickhouse = kaspa_clickhouse.clone();
            tokio::spawn(async move {
                run_kaspa_provenance_sync(
                    kaspa_chain,
                    kaspa_pool,
                    kaspa_clickhouse,
                    kaspa_shutdown_rx,
                )
                .await;
            });
        }

        // Auto-backfill ClickHouse from PostgreSQL in background (non-blocking).
        // SyncEngine starts immediately so new blocks are indexed while CH catches up.
        // Retries indefinitely with exponential backoff on failure.
        {
            let backfill_sinks = sinks.clone();
            let backfill_chain_name = chain.name.clone();
            let backfill_chain_id = chain.chain_id;
            tokio::spawn(async move {
                let mut attempt: u32 = 0;
                loop {
                    match backfill_sinks.backfill_clickhouse(backfill_chain_id).await {
                        Ok(()) => break,
                        Err(e) => {
                            attempt += 1;
                            let delay_secs = 10u64.min(2u64.saturating_pow(attempt));
                            error!(
                                error = %e,
                                chain = %backfill_chain_name,
                                attempt,
                                retry_in_secs = delay_secs,
                                "ClickHouse backfill failed, retrying"
                            );
                            tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
                        }
                    }
                }
            });
        }

        // Create sync engine with throttled pool and configured sinks (retry on transient RPC failures)
        let mut engine = loop {
            match SyncEngine::new(throttled_pool.clone(), sinks.clone(), &chain.rpc_url).await {
                Ok(e) => {
                    break e
                        .with_broadcaster(broadcaster)
                        .with_batch_size(chain.batch_size)
                        .with_concurrency(chain.concurrency)
                        .with_backfill_first(backfill_first)
                        .with_head_delay(
                            chain.head_delay_blocks,
                            chain.max_head_delay_blocks,
                            chain.head_delay_window_secs,
                        )
                        .with_trust_rpc(trust_rpc)
                        .with_trace_fallback(chain.trace_fallback_rpc_url.as_deref())
                        .with_tracing(enable_tracing);
                }
                Err(e) => {
                    warn!(error = %e, chain = %chain.name, "Failed to create sync engine, retrying in 10s");
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                }
            }
        };

        if let Err(e) = engine.run(shutdown_rx).await {
            error!(error = %e, chain = %chain.name, "Sync engine failed");
        }
    });
}

/// Seed in-memory ClickHouse watermarks and row counts from existing data.
async fn seed_metrics_from_clickhouse(sink: &ClickHouseSink) {
    for table in ["blocks", "txs", "logs", "receipts"] {
        if let Ok(Some(max)) = sink.max_block_in_table(table).await {
            tidx::metrics::update_sink_watermark("clickhouse", table, max);
        }
        if let Ok(count) = sink.row_count(table).await {
            if count > 0 {
                tidx::metrics::increment_sink_row_count("clickhouse", table, count);
            }
        }
    }
}

/// Seed in-memory watermarks and row counts from existing database data.
/// Uses index-only scans for watermarks (instant) and pg_stat for approximate row counts.
async fn seed_metrics_from_db(pool: &tidx::db::Pool) {
    let Ok(conn) = pool.get().await else { return };

    // Seed watermarks: MAX(block_num) per table (fast, index-only scans)
    for (table, col) in [
        ("blocks", "num"),
        ("txs", "block_num"),
        ("logs", "block_num"),
        ("receipts", "block_num"),
    ] {
        let query = format!("SELECT MAX({col}) FROM {table}");
        if let Ok(row) = conn.query_one(&query, &[]).await {
            if let Some(max) = row.get::<_, Option<i64>>(0) {
                tidx::metrics::update_sink_watermark("postgres", table, max);
            }
        }
    }

    // Seed approximate row counts from pg_stat (instant, no table scan)
    let query = "SELECT relname, n_live_tup FROM pg_stat_user_tables WHERE relname IN ('blocks', 'txs', 'logs', 'receipts')";
    if let Ok(rows) = conn.query(query, &[]).await {
        for row in rows {
            let table: String = row.get(0);
            let count: i64 = row.get(1);
            if count > 0 {
                tidx::metrics::increment_sink_row_count("postgres", &table, count as u64);
            }
        }
    }
}

/// The public /query transaction runs on the API pool; as a superuser session
/// its SET LOCAL ROLE could be undone. run_migrations warns for the main pool.
async fn warn_if_superuser(pool: &db::Pool, chain: &str) {
    if db::connected_as_superuser(pool).await.unwrap_or(false) {
        warn!(chain = %chain, "api_pg_url connects as a Postgres superuser; use the app role from db/app_role.sql");
    }
}
