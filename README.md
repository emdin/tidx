<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/banner-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset=".github/banner-light.svg">
    <img alt="iidx" src=".github/banner-light.svg" width="100%">
  </picture>
</p>

<p align="center">
  <a href="https://igralabs.com">Website</a> •
  <a href="https://igra-labs.gitbook.io/igralabs-docs">Docs</a> •
  <a href="https://explorer.igralabs.com">Explorer</a> •
  <a href="#quickstart">Quickstart</a> •
  <a href="#installation">Installation</a> •
  <a href="#configuration">Configuration</a> •
  <a href="#http-api">API</a> •
  <a href="#sync-architecture">Sync</a>
</p>

---

**tidx** is the chain data indexer behind the Igra explorer and analytics stack. It ingests blocks, transactions, receipts, logs, token activity, and contract metadata from Igra Network and other EVM / reth-based chains into PostgreSQL and ClickHouse for fast serving and deep analytics.

Igra Network is positioned by Igra Labs as an Ethereum-compatible programmable layer on Kaspa BlockDAG, combining Ethereum's flexibility with Bitcoin-grade proof-of-work security. In practice, `tidx` is the data plane that makes that chain operable: explorer pages, Grafana dashboards, token analytics, investigator workflows, and chain monitoring all sit on top of it.

## Features

- **Igra-first indexing** — Built to serve explorer, dashboard, and investigation workloads for Igra Network
- **Dual Storage** — PostgreSQL for transactional lookups, ClickHouse for analytics and large scans
- **Explorer + API Surface** — One binary serves sync, SQL API, explorer routes, metrics, and admin metadata endpoints
- **RPC Compatibility** — Uses `eth_getBlockReceipts` when available and falls back to batched `eth_getTransactionReceipt` for stricter L2 RPCs
- **Reorg-aware sync** — Validates canonical history and repairs orphaned segments when the upstream chain reorgs
- **Lazy decoding** — Query decoded events or calldata by ABI signature without pre-registering contracts
- **Operational visibility** — Prometheus, Grafana, ClickHouse dashboards, and investigator query packs are included in-repo

## Table of Contents

- [Igra Context](#igra-context)
- [Quickstart](#quickstart)
- [Overview](#overview)
- [Installation](#installation)
- [Configuration](#configuration)
- [CLI](#cli)
- [HTTP API](#http-api)
- [Schemas](#schemas)
- [Sync Architecture](#sync-architecture)
- [Development](#development)
- [License](#license)

## Igra Context

Igra Labs describes Igra Network as a programmable layer on Kaspa BlockDAG. The public site and docs emphasize a few ideas that matter directly to this indexer:

- **EVM compatibility** — explorer, contract, token, and wallet flows need to look and feel familiar to Ethereum users
- **Proof-of-work / BlockDAG context** — indexing must tolerate non-trivial chain reorg behavior, which is why this fork leans on reorg validation and recovery
- **IgReth execution client** — the stack is designed for reth-based execution, but remains usable against generic EVM RPC endpoints
- **Operator-grade visibility** — public explorer pages are only part of the story; the same indexed data powers dashboards, financial views, and security investigations

Official Igra links:

- Website: <https://igralabs.com>
- Docs: <https://igra-labs.gitbook.io/igralabs-docs>
- Explorer: <https://explorer.igralabs.com>
- Governance: <https://governance.igralabs.com>

## Quickstart

```bash
git clone https://github.com/reshmem/tidx.git
cd tidx
git checkout igra

# create a config from scratch or copy deploy/testprod/config.toml
cargo run -- init --output config.toml

# start the indexer + HTTP API + explorer
cargo run -- up --config ./config.toml
```

## Overview

At Igra, `tidx` is meant to sit between the chain RPC and everything user-facing:

- the explorer reads recent blocks, transactions, receipts, logs, labels, and contract metadata
- Grafana uses ClickHouse for rankings, trend charts, and investigator drilldowns
- operations use `/status`, Prometheus metrics, and PostgreSQL sync state to monitor lag and gaps

The sync engine writes to PostgreSQL and ClickHouse in parallel. Use the `engine` query parameter to choose which backend to query:

```
                                              ┌─────────────────────┐
                                              │      /query         │
                                              │                     │
                                              │  ?signature=...     │◄─── Lazy event decoding
                                              │  ?engine=...        │     (no pre-registration)
                                              └──────────┬──────────┘
                                                         │
              ┌──────────────────────────────────────────┼──────────────────────────────────────────┐
              │                                          │                                          │
              ▼                                          ▼                                          ▼
┌─────────────────────┐                    ┌─────────────────────┐                    ┌─────────────────────┐
│    PostgreSQL       │                    │     ClickHouse      │                    │  Materialized Views │
│    (OLTP)           │                    │      (OLAP)         │ ─────────────────► │  (auto-updated)     │
│                     │                    │                     │                    │                     │
└─────────┬───────────┘                    └─────────┬───────────┘                    └─────────────────────┘
          │                                          │
          └──────────────────┬───────────────────────┘
                             │
                     ┌───────┴───────┐
                     │  Dual Sink    │
                     └───────┬───────┘
                             │
                     ┌───────┴───────┐
                     │  Sync Engine  │
                     └───────────────┘
```

```bash
# PostgreSQL (OLTP) - last 10 transfers from an address
curl "https://tidx.example.com/query \
  ?chainId=38833 \
  &signature=Transfer(address,address,uint256) \
  &sql=SELECT * FROM Transfer WHERE from = '0x...' ORDER BY block_num DESC LIMIT 10"

# ClickHouse (OLAP) - same query, faster for large scans
curl "https://tidx.example.com/query \
  ?chainId=38833 \
  &engine=clickhouse \
  &signature=Transfer(address,address,uint256) \
  &sql=SELECT * FROM Transfer WHERE from = '0x...' ORDER BY block_num DESC LIMIT 10"

# ClickHouse (OLAP) - query pre-computed views
curl "https://tidx.example.com/views?chainId=38833"
> {"ok":true,"views":[{"name":"top_holders","columns":[{"name":"token","type":"String"},{"name":"holder","type":"String"},{"name":"balance","type":"UInt256"}]}]}

curl "https://tidx.example.com/query \
  ?chainId=38833 \
  &engine=clickhouse \
  &sql=SELECT * FROM top_holders WHERE token = '0x...' LIMIT 10"
```

## Installation

### Docker

```bash
git clone https://github.com/reshmem/tidx.git
cd tidx
git checkout igra
docker build -t reshmem/tidx:igra .

docker run \
  -v "$(pwd)/config.toml:/config.toml" \
  reshmem/tidx:igra \
  up --config /config.toml
```

### From Source

```bash
git clone https://github.com/reshmem/tidx.git
cd tidx
git checkout igra
cargo build --release
```

## Configuration

tidx uses a `config.toml` file to configure the indexer.

### Example

```toml
# config.toml

[http]
enabled = true
port = 8080
bind = "0.0.0.0"
trusted_cidrs = ["100.64.0.0/10"]   # Optional: trusted IPs for admin operations (e.g., Tailscale)

[prometheus]
enabled = true
port = 9090

[[chains]]
name = "igra"
chain_id = 38833
rpc_url = "https://rpc.igralabs.com:8545"
pg_url = "postgres://tidx_app@localhost:5432/tidx_igra"   # not the superuser; see below
pg_password_env = "TIDX_PG_PASSWORD"  # Password from environment variable
batch_size = 100

# Optional: ClickHouse for OLAP queries
[chains.clickhouse]
enabled = true
url = "http://clickhouse:8123"
database = "tidx_38833"
```

### Database role

Run the engine as an ordinary role, not the Postgres superuser. With a superuser, any gap in the `/query` validator becomes file access and code execution on the database host. `db/app_role.sql` creates `tidx_app`, which owns the schema and has no other privileges, and `tidx_query`, the role public `/query` runs as. Run it once as the superuser, then set the password and point `pg_url` at `tidx_app`:

```
psql -U <superuser> -d tidx_igra -f db/app_role.sql
psql -U <superuser> -d tidx_igra      # then: \password tidx_app
```

Set the password with `\password` (it sends a hash) or after `SET log_statement = 'none'` in the same session. With `log_statement = ddl`, a plain `ALTER ROLE ... PASSWORD '...'` is written to the Postgres log in clear text.

The script is idempotent: it also strips extra attributes and role memberships from existing `tidx_app`/`tidx_query` roles. On a database that already has data, stop the engine first, because changing owners briefly locks each table. `tidx up` logs a warning at startup while it is connected as a superuser, including through `api_pg_url`. When a superuser does run the migrations (for example a backfill CLI still on the old URL) and `tidx_app` exists, it re-applies `app_role.sql` and migrates as `tidx_app`, so everything stays owned by it.

### Reference

```
[http]                                             HTTP server configuration
├── enabled                 bool      = true         Enable HTTP API server
├── port                    u16       = 8080         HTTP server port
├── bind                    string    = "0.0.0.0"    Bind address
├── trusted_cidrs           string[]  = []           Trusted CIDRs for admin ops (e.g., Tailscale)
├── admin_token_env         string    (optional)     Env var with a shared secret; admin ops then also need `Authorization: Bearer <secret>` (unset/empty var = all admin ops denied). The explorer UI does not send it, so its admin panel is hidden while this is set; use the API or CLI
├── query_rate_limit_per_minute u32   = 0            Per-client /query limit (0 = off); client = real caller behind a trusted proxy. Internal callers in `trusted_cidrs` are limited too unless exempted
├── query_rate_limit_burst  u32       = 0            Requests allowed at once before the rate applies (0 = per_minute)
├── query_rate_limit_exempt string[]  = []           Client CIDRs (or bare IPs) never rate-limited, by either /query limit
├── query_rejected_limit_per_hour u32 = 0            Per-client allowance for /query requests the SQL filter refuses (0 = off). Once used up, every /query from that client gets 429 until it refills. Queries that pass the filter never count
├── query_rejected_limit_burst u32    = 0            Refusals allowed at once before the hourly rate applies (0 = per_hour)
└── query_keys_file         string    (optional)     API key list for /query; see "API keys" below

[prometheus]                                       Prometheus metrics server
├── enabled                 bool      = true         Enable metrics endpoint
└── port                    u16       = 9090         Metrics server port

[[chains]]                                         Chain configuration 
├── name                    string    (required)     Display name for logging
├── chain_id                u64       (required)     Chain ID
├── rpc_url                 string    (required)     JSON-RPC endpoint URL
├── pg_url                  string    (required)     PostgreSQL connection string
├── pg_password_env         string    (optional)     Env var name for PostgreSQL password
├── api_pg_url              string    (optional)     Separate PostgreSQL URL for API (e.g., read replica)
├── api_pg_password_env     string    (optional)     Env var name for API PostgreSQL password
├── batch_size              u64       = 100          Blocks per RPC batch request
└── [clickhouse]                                     ClickHouse OLAP settings
    ├── enabled             bool      = false        Enable ClickHouse OLAP queries
    ├── url                 string    = "http://clickhouse:8123"  ClickHouse HTTP URL
    ├── query_user          string    (optional)     User for public /query (SELECT-only); falls back to `user`
    └── query_password_env  string    (optional)     Env var name for `query_user`'s password
```

## CLI

```
Usage: tidx <COMMAND>

Commands:
  init         Initialize a new config.toml
  up           Start syncing blocks from the chain (continuous) and serve HTTP API
  status       Show sync status
  query        Run a SQL query (use --signature to decode event logs)
  views        Manage ClickHouse materialized views
  upgrade      Update tidx to the latest version
  help         Print this message or the help of the given subcommand(s)

Options:
  -h, --help  Print help
```

### `tidx init`

```
Initialize a new config.toml

Usage: tidx init [OPTIONS]

Options:
  -o, --output <OUTPUT>  Output path for config file [default: config.toml]
      --force            Overwrite existing config file
  -h, --help             Print help
```

### `tidx up`

```
Start syncing blocks from the chain (continuous) and serve HTTP API

Usage: tidx up [OPTIONS]

Options:
  -c, --config <CONFIG>  Path to config file [default: config.toml]
  -h, --help             Print help
```

### `tidx status`

```
Show sync status

Usage: tidx status [OPTIONS]

Options:
  -c, --config <CONFIG>  Path to config file [default: config.toml]
  -w, --watch            Watch mode - continuously update status
      --json             Output as JSON
  -h, --help             Print help
```

### `tidx query`

```
Run a SQL query (use --signature to decode event logs)

Usage: tidx query [OPTIONS] <SQL>

Arguments:
  <SQL>  SQL query (SELECT only). Use event name from --signature as table

Options:
  -u, --url <URL>              TIDX HTTP API URL (e.g., http://localhost:8080)
  -n, --chain-id <CHAIN_ID>   Chain ID to query (uses first chain if not specified)
  -e, --engine <ENGINE>        Force query engine (postgres, clickhouse)
  -f, --format <FORMAT>        Output format (table, json, csv, toon) [default: table]
  -l, --limit <LIMIT>          Maximum rows to return [default: 10000]
  -s, --signature <SIGNATURE>  Event signature to create a CTE
  -t, --timeout <TIMEOUT>      Query timeout in milliseconds [default: 30000]
  -c, --config <CONFIG>        Path to config file [default: config.toml]
  -h, --help                   Print help
```

### `tidx views`

```
Manage ClickHouse materialized views

Usage: tidx views --url <URL> <COMMAND>

Commands:
  list    List all views for a chain
  get     Get view details
  create  Create a new materialized view
  delete  Delete a view

Options:
      --url <URL>  TIDX HTTP API URL [env: TIDX_URL]
  -h, --help       Print help
```

### `tidx upgrade`

```
Update tidx to the latest version

Usage: tidx upgrade

Downloads and replaces the current binary from GitHub releases.
```

### Examples

```bash
# Start with config
tidx up --config config.toml

# Watch sync status (updates every second)
tidx status --watch

# Run SQL query
tidx query "SELECT COUNT(*) FROM txs"

# Query with event decoding
tidx query \
  --signature "Transfer(address indexed from, address indexed to, uint256 value)" \
  "SELECT * FROM Transfer LIMIT 10"

# List views
tidx views --url https://tidx.example.com list --chain-id 38833

# Create a view (must be run from trusted IP)
tidx views --url https://tidx.example.com create \
  --chain-id 38833 \
  --name top_holders \
  --sql "SELECT holder, SUM(balance) as total FROM balances GROUP BY holder" \
  --order-by holder

# Self-update
tidx upgrade
```

## HTTP API

tidx exposes a HTTP API for querying the indexer.

### Examples

```bash
# Point lookup (auto-routed to PostgreSQL)
curl "https://tidx.example.com/query?chainId=38833&sql=SELECT * FROM blocks WHERE num = 12345"
> {"columns":["num","hash","timestamp"],"rows":[[12345,"0xabc...","2024-01-01T00:00:00Z"]],"row_count":1,"engine":"postgres","ok":true}

# Aggregation (auto-routed to ClickHouse)
curl "https://tidx.example.com/query?chainId=38833&sql=SELECT type, COUNT(*) FROM txs GROUP BY type"
> {"columns":["type","count"],"rows":[[0,50000],[2,120000]],"row_count":2,"engine":"clickhouse","ok":true}

# Status
curl https://tidx.example.com/status
> {"ok":true,"chains":[{"chain_id":38833,"synced_num":567890,"head_num":567890,"lag":0}]}
```

### Reference

```
GET  /health                                             Health check
GET  /status                                             Sync status for all chains
GET  /query                                              Execute SQL query
     ?sql                   string    (required)         SQL query (SELECT only)
     ?chainId               number    (required)         Chain ID to query
     ?signature             string                       Event signature for CTE generation
     ?engine                string    = postgres         Query engine: postgres or clickhouse
     ?live                  bool      = false            Enable SSE streaming (postgres only)
GET  /views?chainId=                                     List materialized views
GET  /views/{name}?chainId=                              Get view details
POST /views                                              Create view (trusted IP only)
DELETE /views/{name}?chainId=                            Delete view (trusted IP only)
GET  /metrics                                            Prometheus metrics
```

### API keys

With `query_keys_file` set, `/query` checks `Authorization: Bearer <key>`:

| Request | `required = false` | `required = true` |
|---|---|---|
| Listed key | runs | runs |
| `Authorization` header without a listed key | 401 | 401 |
| No `Authorization` header | runs | 401 |

The file lists each key's SHA-256 hash, never the key itself:

```toml
required = false

[keys]
analytics = "<sha256 hex of the key>"   # name: 1-64 of A-Z a-z 0-9 _ - .
```

```bash
key="tidx_$(openssl rand -hex 32)"
printf '%s' "$key" | sha256sum   # the hash for the file; give $key to the client
```

The file is read again on every `/query` request, so adding, revoking and
requiring keys needs no restart. Replace it atomically (write a new file, then
rename it over the old one), or a request may read it half-written. A list
with a mistake (unknown field, bad hash, duplicate hash) is not loaded: the
previous list stays in force and the error is logged. If no list has ever
loaded, `/query` answers 503. A wrong key counts against
`query_rejected_limit_*` like a refused query. `tidx_query_requests_total`
counts requests by caller: key name, `anonymous`, `invalid_key` or `no_key`.

A live stream (`live=true`) checks its key again before each update, so
revoking the key or requiring one also ends streams that are already open.

The built-in explorer (`/explore`) does not use `/query`: it reads through
fixed, named queries at `/explore/api/q/<name>`, which take typed values
(`block`, `tx`, `address`, `page`), need no key, and share `/query`'s rate
limit, database role and row and time limits. So `required = true` leaves the
explorer working. To move clients over without breaking them: start with
`required = false`, give each client its key, wait until `anonymous` stops
growing, then set `required = true`.

### Views API

Manage ClickHouse materialized views for pre-computed analytics. Views are stored in `analytics_{chainId}` database and auto-update on new data.

**Note:** POST and DELETE require connection from a trusted IP (configured via `trusted_cidrs`) and, when `admin_token_env` is set, `Authorization: Bearer <token>`. `tidx import-blockscout` reads the token from `TIDX_ADMIN_TOKEN` (or `--admin-token`).

#### List Views

```bash
curl "https://tidx.example.com/views?chainId=38833"
```

```json
{
  "ok": true,
  "views": [
    {
      "name": "token_holders",
      "engine": "MaterializedView",
      "database": "analytics_38833",
      "columns": [
        {"name": "token", "type": "String"},
        {"name": "holder", "type": "String"},
        {"name": "balance", "type": "UInt256"}
      ]
    }
  ]
}
```

#### Create View (trusted IP only)

```bash
curl -X POST "https://tidx.example.com/views" \
  -H "Content-Type: application/json" \
  -d '{
    "chainId": 38833,
    "name": "token_holders",
    "sql": "SELECT token, holder, sum(balance) AS balance FROM token_balances GROUP BY token, holder HAVING balance > 0",
    "orderBy": ["token", "holder"]
  }'
```

| Field | Required | Description |
|-------|----------|-------------|
| `chainId` | yes | Target chain ID |
| `name` | yes | View name (alphanumeric + underscore) |
| `sql` | yes | SELECT statement for the view |
| `orderBy` | yes | Primary key columns for table sorting |
| `engine` | no | ClickHouse engine (default: `SummingMergeTree()`) |

This creates:
1. Target table `analytics_{chainId}.{name}` with inferred schema
2. Materialized view `analytics_{chainId}.{name}_mv` that auto-populates on inserts
3. Backfills existing data from the source query

#### Get View Details

```bash
curl "https://tidx.example.com/views/token_holders?chainId=38833"
```

```json
{
  "ok": true,
  "view": {"name": "token_holders", "engine": "View", "database": "analytics_38833"},
  "definition": "CREATE VIEW analytics_38833.token_holders AS SELECT ...",
  "row_count": 1234567
}
```

#### Delete View (trusted IP only)

```bash
curl -X DELETE "https://tidx.example.com/views/token_holders?chainId=38833"
```

```json
{
  "ok": true,
  "deleted": ["token_holders_mv", "token_holders"]
}
```

#### Query Views

Views are auto-prefixed with `analytics_{chainId}` when using `engine=clickhouse`:

```bash
# Query the view (auto-prefixed)
curl "https://tidx.example.com/query?chainId=38833&engine=clickhouse&sql=SELECT * FROM token_holders WHERE token = '0x...' ORDER BY balance DESC LIMIT 10"
```

## Schemas

All tables use composite primary keys with timestamps for efficient range queries:

### blocks

| Column | Type | Description |
|--------|------|-------------|
| `num` | `INT8` | Block number |
| `hash` | `BYTEA` | Block hash |
| `parent_hash` | `BYTEA` | Parent block hash |
| `timestamp` | `TIMESTAMPTZ` | Block timestamp |
| `timestamp_ms` | `INT8` | Block timestamp (milliseconds) |
| `gas_limit` | `INT8` | Gas limit |
| `gas_used` | `INT8` | Gas used |
| `miner` | `BYTEA` | Block producer |
| `extra_data` | `BYTEA` | Extra data field |

### txs

| Column | Type | Description |
|--------|------|-------------|
| `block_num` | `INT8` | Block number |
| `block_timestamp` | `TIMESTAMPTZ` | Block timestamp |
| `idx` | `INT4` | Transaction index |
| `hash` | `BYTEA` | Transaction hash |
| `type` | `INT2` | Transaction type |
| `from` | `BYTEA` | Sender address |
| `to` | `BYTEA` | Recipient address |
| `value` | `TEXT` | Transfer value (wei) |
| `input` | `BYTEA` | Calldata |
| `gas_limit` | `INT8` | Gas limit |
| `max_fee_per_gas` | `TEXT` | Max fee per gas |
| `max_priority_fee_per_gas` | `TEXT` | Max priority fee |
| `gas_used` | `INT8` | Gas consumed |
| `nonce_key` | `BYTEA` | Reserved for chain-specific nonce metadata |
| `nonce` | `INT8` | Nonce value |
| `fee_token` | `BYTEA` | Optional chain-specific fee token metadata |
| `calls` | `JSONB` | Optional chain-specific call metadata |
| `call_count` | `INT2` | Call count metadata (defaults to `1`) |
| `valid_before` | `INT8` | Optional chain-specific validity window start |
| `valid_after` | `INT8` | Optional chain-specific validity window end |
| `signature_type` | `INT2` | Optional chain-specific signature metadata |

### logs

| Column | Type | Description |
|--------|------|-------------|
| `block_num` | `INT8` | Block number |
| `block_timestamp` | `TIMESTAMPTZ` | Block timestamp |
| `log_idx` | `INT4` | Log index |
| `tx_idx` | `INT4` | Transaction index |
| `tx_hash` | `BYTEA` | Transaction hash |
| `address` | `BYTEA` | Emitting contract |
| `selector` | `BYTEA` | Event selector (topic0) |
| `topics` | `BYTEA[]` | All topics |
| `data` | `BYTEA` | Event data |

### receipts

| Column | Type | Description |
|--------|------|-------------|
| `block_num` | `INT8` | Block number |
| `block_timestamp` | `TIMESTAMPTZ` | Block timestamp |
| `tx_idx` | `INT4` | Transaction index |
| `tx_hash` | `BYTEA` | Transaction hash |
| `from` | `BYTEA` | Sender address |
| `to` | `BYTEA` | Recipient address |
| `contract_address` | `BYTEA` | Created contract (if deploy) |
| `gas_used` | `INT8` | Gas consumed |
| `cumulative_gas_used` | `INT8` | Cumulative gas in block |
| `effective_gas_price` | `TEXT` | Actual gas price paid |
| `status` | `INT2` | Success (1) or failure (0) |
| `fee_payer` | `BYTEA` | Effective fee payer identity (`from` on standard EVM chains) |

### sync_state

| Column | Type | Description |
|--------|------|-------------|
| `chain_id` | `INT8` | Chain identifier |
| `head_num` | `INT8` | Remote chain head from RPC |
| `synced_num` | `INT8` | Highest contiguous block (no gaps from backfill_num to here) |
| `tip_num` | `INT8` | Highest block near chain head (realtime follows this) |
| `backfill_num` | `INT8` | Lowest synced block going backwards (NULL=not started, 0=complete) |
| `started_at` | `TIMESTAMPTZ` | Sync start time |
| `updated_at` | `TIMESTAMPTZ` | Last update time |

## Sync Architecture

tidx uses two concurrent sync operations: **Realtime** follows the chain head, while **Gap Sync** fills all missing blocks from most recent to earliest.

```
Block Numbers:  0                                                              HEAD
                │                                                                │
                ▼                                                                ▼
    ════════════╪════════════════════════════════════════════════════════════════╪═══▶ time
                │                                                                │
    INDEXED:    ░░░░░░░░░░░████████████████░░░░░░░░░░░░░░░░░░░░░░░░░░░██████████
                │          │               │                           │        │
                ▼          ▼               ▼                           ▼        ▼
              genesis    gap 2           gap 1                      tip_num   head_num
               (0)     (fills 2nd)    (fills 1st)                   (1900)    (2000)
                │                                                              │
                │◄─────────────────── GAP SYNC ───────────────────────────────►│
                │           Fills ALL gaps, most recent first                  │
                │                                                    └─────────┘
                │                                                     REALTIME
                │                                                  (following head)
                │
                └─── Eventually reaches genesis (block 0)

Legend:
  ████  = indexed blocks
  ░░░░  = gaps (missing blocks)
```

| Operation | Description |
|-----------|-------------|
| **Realtime** | Follows chain head immediately, maintains ~0 lag |
| **Gap Sync** | Detects all gaps, fills from most recent to earliest |

Gap sync finds discontinuities via SQL and adds the gap from genesis to the first synced block. Gaps are sorted by end block descending (most recent first) and filled one at a time. Recent gaps are prioritized so users can query recent data during initial sync.

## Development

### Prerequisites

- [Rust 1.75+](https://rustup.rs/)
- [Docker](https://docs.docker.com/get-docker/)
- [PostgreSQL](https://www.postgresql.org/download/)

### Make Commands

```bash
make up                Start services (use LOCALNET=1 for localnet)
make down              Stop all services
make logs              Tail indexer logs
make build             Build Docker image
make seed              Generate transactions

make bench             Run benchmarks
make check             Run clippy lints
make test              Run tests

make clean             Stop services and clean
```

## License

[LICENSE](./LICENSE)

## Acknowledgments

- [golden-axe](https://github.com/indexsupply/golden-axe) — Inspiration for everything.
- Thanks to the Tempo team for sharing the original project and making this fork practical to build on.
