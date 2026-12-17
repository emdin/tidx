//! Fixed, named read queries for the explorer page.
//!
//! The explorer used to send its own SQL to `/query` from the browser, so
//! `/query` had to stay open to callers without an API key. The statements now
//! live here; the page picks one by name and passes typed values, which are
//! checked before they are written into the statement.

use serde::Deserialize;

/// Rows per page; the explorer's `PAGE_SIZE` must match.
pub const PAGE_SIZE: u64 = 25;
/// Deeper pages cost Postgres a scan of every row before them.
pub const MAX_PAGE: u64 = 1_000;

#[derive(Debug, Default, Deserialize)]
pub struct NamedParams {
    #[serde(rename = "chainId", alias = "chain_id")]
    pub chain_id: Option<u64>,
    pub block: Option<u64>,
    pub tx: Option<String>,
    pub address: Option<String>,
    pub page: Option<u64>,
}

/// Placeholders: `{block}`, `{tx}`, `{address}`, `{address_topic}` (the
/// address as a 32-byte log topic), `{offset}` (from `page`), `{page_size}`,
/// `{transfer_topic}`, `{approval_topic}`.
const QUERIES: &[(&str, &str)] = &[
    (
        "home_recent_txs",
        r#"
        SELECT
          txs.block_num,
          txs.idx,
          encode(txs.hash, 'hex') AS hash,
          CASE
            WHEN octet_length(txs.input) >= 4 THEN encode(substring(txs.input FROM 1 FOR 4), 'hex')
            ELSE NULL
          END AS selector,
          encode(txs.input, 'hex') AS input_data,
          encode(txs."from", 'hex') AS from_addr,
          encode(txs."to", 'hex') AS to_addr,
          txs.value,
          txs.gas_used,
          receipts.status,
          COALESCE(blocks.real_timestamp, txs.block_timestamp) AS display_timestamp,
          txs.block_timestamp AS evm_timestamp,
          blocks.timestamp_drift_secs
        FROM txs
        LEFT JOIN receipts ON receipts.tx_hash = txs.hash
        LEFT JOIN blocks ON blocks.num = txs.block_num
        ORDER BY txs.block_num DESC, txs.idx DESC
        LIMIT 8
        "#,
    ),
    (
        "blocks_page",
        r#"
        SELECT
          b.num,
          encode(b.hash, 'hex') AS hash,
          COALESCE(b.real_timestamp, b.timestamp) AS display_timestamp,
          b.timestamp AS evm_timestamp,
          b.timestamp_drift_secs,
          b.gas_used,
          b.gas_limit,
          (SELECT COUNT(*) FROM txs t WHERE t.block_num = b.num) AS tx_count
        FROM blocks b
        ORDER BY b.num DESC
        LIMIT {page_size}
        OFFSET {offset}
        "#,
    ),
    (
        "txs_page",
        r#"
        SELECT
          txs.block_num,
          txs.idx,
          encode(txs.hash, 'hex') AS hash,
          CASE
            WHEN octet_length(txs.input) >= 4 THEN encode(substring(txs.input FROM 1 FOR 4), 'hex')
            ELSE NULL
          END AS selector,
          encode(txs.input, 'hex') AS input_data,
          encode(txs."from", 'hex') AS from_addr,
          encode(txs."to", 'hex') AS to_addr,
          txs.value,
          txs.gas_used,
          receipts.status,
          COALESCE(blocks.real_timestamp, txs.block_timestamp) AS display_timestamp,
          txs.block_timestamp AS evm_timestamp,
          blocks.timestamp_drift_secs
        FROM txs
        LEFT JOIN receipts ON receipts.tx_hash = txs.hash
        LEFT JOIN blocks ON blocks.num = txs.block_num
        ORDER BY txs.block_num DESC, txs.idx DESC
        LIMIT {page_size}
        OFFSET {offset}
        "#,
    ),
    (
        "block",
        r#"
        SELECT
          num,
          encode(hash, 'hex') AS hash,
          encode(parent_hash, 'hex') AS parent_hash,
          COALESCE(real_timestamp, timestamp) AS display_timestamp,
          timestamp AS evm_timestamp,
          real_timestamp,
          real_timestamp_ms,
          timestamp_drift_secs,
          l1_block_count,
          l1_last_daa_score,
          encode(parent_beacon_block_root, 'hex') AS parent_beacon_block_root,
          gas_used,
          gas_limit,
          encode(miner, 'hex') AS miner
        FROM blocks
        WHERE num = {block}
        LIMIT 1
        "#,
    ),
    (
        "block_txs",
        r#"
        SELECT
          txs.block_num,
          COALESCE(blocks.real_timestamp, txs.block_timestamp) AS display_timestamp,
          txs.block_timestamp AS evm_timestamp,
          txs.idx,
          encode(txs.hash, 'hex') AS hash,
          encode(txs."from", 'hex') AS from_addr,
          encode(txs."to", 'hex') AS to_addr,
          txs.gas_used,
          txs.value,
          receipts.status
        FROM txs
        LEFT JOIN receipts ON receipts.tx_hash = txs.hash
        LEFT JOIN blocks ON blocks.num = txs.block_num
        WHERE txs.block_num = {block}
        ORDER BY txs.idx ASC
        LIMIT {page_size}
        OFFSET {offset}
        "#,
    ),
    (
        "block_withdrawals",
        r#"
        SELECT
          block_num,
          block_timestamp,
          idx,
          withdrawal_index,
          encode(index_le, 'hex') AS index_le,
          validator_index,
          encode(address, 'hex') AS address,
          amount_gwei,
          amount_sompi
        FROM l2_withdrawals
        WHERE block_num = {block}
        ORDER BY idx ASC
        LIMIT 250
        "#,
    ),
    (
        "block_counts",
        r#"
        SELECT
          (SELECT COUNT(*) FROM txs WHERE block_num = {block}) AS tx_count,
          (SELECT COUNT(*) FROM logs WHERE block_num = {block}) AS log_count,
          (SELECT COUNT(*) FROM receipts WHERE block_num = {block}) AS receipt_count,
          (SELECT COUNT(*) FROM l2_withdrawals WHERE block_num = {block}) AS withdrawal_count,
          (SELECT COALESCE(SUM(amount_sompi), 0) FROM l2_withdrawals WHERE block_num = {block}) AS withdrawal_amount_sompi
        "#,
    ),
    (
        "tx",
        r#"
        SELECT
          txs.block_num,
          COALESCE(blocks.real_timestamp, txs.block_timestamp) AS display_timestamp,
          txs.block_timestamp AS evm_timestamp,
          txs.idx,
          encode(txs.hash, 'hex') AS hash,
          CASE
            WHEN octet_length(txs.input) >= 4 THEN encode(substring(txs.input FROM 1 FOR 4), 'hex')
            ELSE NULL
          END AS selector,
          encode(txs.input, 'hex') AS input_data,
          encode(txs."from", 'hex') AS from_addr,
          encode(txs."to", 'hex') AS to_addr,
          txs.value,
          txs.gas_limit,
          txs.gas_used,
          txs.nonce,
          txs.type,
          receipts.status,
          receipts.effective_gas_price,
          receipts.cumulative_gas_used,
          encode(receipts.contract_address, 'hex') AS contract_address
        FROM txs
        LEFT JOIN receipts ON receipts.tx_hash = txs.hash
        LEFT JOIN blocks ON blocks.num = txs.block_num
        WHERE txs.hash = decode('{tx}', 'hex')
        LIMIT 1
        "#,
    ),
    (
        "tx_logs",
        r#"
        SELECT
          log_idx,
          encode(address, 'hex') AS address,
          encode(topic0, 'hex') AS topic0,
          encode(topic1, 'hex') AS topic1,
          encode(topic2, 'hex') AS topic2,
          encode(topic3, 'hex') AS topic3,
          octet_length(data) AS data_length
        FROM logs
        WHERE tx_hash = decode('{tx}', 'hex')
        ORDER BY log_idx ASC
        LIMIT 250
        "#,
    ),
    (
        "tx_kaspa_submission",
        r#"
        SELECT
          encode(kaspa_txid, 'hex') AS kaspa_txid,
          created_at
        FROM kaspa_l2_submissions
        WHERE l2_tx_hash = decode('{tx}', 'hex')
        LIMIT 1
        "#,
    ),
    (
        "address_summary",
        r#"
        SELECT
          (SELECT COUNT(*) FROM txs WHERE "from" = decode('{address}', 'hex') OR "to" = decode('{address}', 'hex')) AS tx_count,
          (SELECT COUNT(*) FROM txs WHERE "from" = decode('{address}', 'hex')) AS sent_count,
          (SELECT COUNT(*) FROM txs WHERE "to" = decode('{address}', 'hex')) AS received_count,
          (SELECT COUNT(*) FROM logs WHERE address = decode('{address}', 'hex') OR topic1 = decode('{address_topic}', 'hex') OR topic2 = decode('{address_topic}', 'hex') OR topic3 = decode('{address_topic}', 'hex')) AS related_logs,
          (SELECT MIN(block_num) FROM (
            SELECT block_num FROM txs WHERE "from" = decode('{address}', 'hex') OR "to" = decode('{address}', 'hex')
            UNION ALL
            SELECT block_num FROM receipts WHERE contract_address = decode('{address}', 'hex')
            UNION ALL
            SELECT block_num FROM logs WHERE address = decode('{address}', 'hex')
          ) AS seen) AS first_seen_block,
          (SELECT MAX(block_num) FROM (
            SELECT block_num FROM txs WHERE "from" = decode('{address}', 'hex') OR "to" = decode('{address}', 'hex')
            UNION ALL
            SELECT block_num FROM receipts WHERE contract_address = decode('{address}', 'hex')
            UNION ALL
            SELECT block_num FROM logs WHERE address = decode('{address}', 'hex')
          ) AS seen) AS last_seen_block,
          EXISTS(SELECT 1 FROM receipts WHERE contract_address = decode('{address}', 'hex')) AS was_created,
          (SELECT MIN(block_num) FROM receipts WHERE contract_address = decode('{address}', 'hex')) AS created_block,
          (SELECT COUNT(*) FROM logs WHERE address = decode('{address}', 'hex')) AS emitted_logs,
          (SELECT COUNT(*) FROM logs WHERE address = decode('{address}', 'hex') AND topic0 = decode('{transfer_topic}', 'hex')) AS transfer_logs,
          (SELECT COUNT(*) FROM logs WHERE address = decode('{address}', 'hex') AND topic0 = decode('{approval_topic}', 'hex')) AS approval_logs,
          (SELECT COUNT(*) FROM kaspa_entries WHERE recipient = decode('{address}', 'hex')) AS kaspa_entry_count,
          (SELECT COALESCE(SUM(amount_sompi), 0) FROM kaspa_entries WHERE recipient = decode('{address}', 'hex')) AS kaspa_entry_amount_sompi,
          (SELECT COUNT(*) FROM kaspa_pending_entries WHERE recipient = decode('{address}', 'hex')) AS kaspa_pending_entry_count,
          (SELECT COALESCE(SUM(amount_sompi), 0) FROM kaspa_pending_entries WHERE recipient = decode('{address}', 'hex')) AS kaspa_pending_entry_amount_sompi,
          (SELECT COUNT(*) FROM l2_withdrawals WHERE address = decode('{address}', 'hex')) AS l2_withdrawal_count,
          (SELECT COALESCE(SUM(amount_sompi), 0) FROM l2_withdrawals WHERE address = decode('{address}', 'hex')) AS l2_withdrawal_amount_sompi
        "#,
    ),
    (
        "address_txs",
        r#"
        SELECT
          txs.block_num,
          COALESCE(blocks.real_timestamp, txs.block_timestamp) AS display_timestamp,
          txs.block_timestamp AS evm_timestamp,
          txs.idx,
          encode(txs.hash, 'hex') AS hash,
          encode(txs."from", 'hex') AS from_addr,
          encode(txs."to", 'hex') AS to_addr,
          txs.value,
          txs.gas_used,
          receipts.status
        FROM txs
        LEFT JOIN receipts ON receipts.tx_hash = txs.hash
        LEFT JOIN blocks ON blocks.num = txs.block_num
        WHERE txs."from" = decode('{address}', 'hex') OR txs."to" = decode('{address}', 'hex')
        ORDER BY txs.block_num DESC, txs.idx DESC
        LIMIT {page_size}
        OFFSET {offset}
        "#,
    ),
    (
        "address_logs",
        r#"
        SELECT
          block_num,
          block_timestamp,
          log_idx,
          tx_idx,
          encode(tx_hash, 'hex') AS tx_hash,
          encode(address, 'hex') AS contract,
          encode(topic0, 'hex') AS topic0,
          encode(topic1, 'hex') AS topic1,
          encode(topic2, 'hex') AS topic2,
          encode(topic3, 'hex') AS topic3,
          CASE
            WHEN address = decode('{address}', 'hex') THEN 'emitted'
            WHEN topic1 = decode('{address_topic}', 'hex') OR topic2 = decode('{address_topic}', 'hex') OR topic3 = decode('{address_topic}', 'hex') THEN 'indexed'
            ELSE 'related'
          END AS relation
        FROM logs
        WHERE address = decode('{address}', 'hex')
           OR topic1 = decode('{address_topic}', 'hex')
           OR topic2 = decode('{address_topic}', 'hex')
           OR topic3 = decode('{address_topic}', 'hex')
        ORDER BY block_num DESC, log_idx DESC
        LIMIT {page_size}
        OFFSET {offset}
        "#,
    ),
    (
        "address_kaspa_entries",
        r#"
        WITH withdrawal_rows AS (
          SELECT
            encode(COALESCE(e.kaspa_txid, p.kaspa_txid), 'hex') AS kaspa_txid,
            w.amount_sompi,
            COALESCE(e.created_at, p.accepted_at) AS created_at,
            p.promote_after,
            w.block_num AS l2_block_num,
            w.idx AS l2_withdrawal_idx,
            w.withdrawal_index,
            w.amount_gwei,
            CASE
              WHEN e.kaspa_txid IS NOT NULL THEN 'final'
              WHEN p.kaspa_txid IS NOT NULL THEN 'pending'
              ELSE 'missing'
            END AS provenance_status,
            'allocation' AS row_kind
          FROM l2_withdrawals w
          LEFT JOIN LATERAL (
            SELECT kaspa_txid, created_at
            FROM kaspa_entries e
            WHERE substring(e.kaspa_txid FROM 25 FOR 8) = w.index_le
              AND e.recipient = w.address
              AND e.amount_sompi = w.amount_sompi
            ORDER BY e.created_at DESC, e.kaspa_txid DESC
            LIMIT 1
          ) e ON true
          LEFT JOIN LATERAL (
            SELECT kaspa_txid, accepted_at, promote_after
            FROM kaspa_pending_entries p
            WHERE substring(p.kaspa_txid FROM 25 FOR 8) = w.index_le
              AND p.recipient = w.address
              AND p.amount_sompi = w.amount_sompi
            ORDER BY p.promote_after ASC, p.kaspa_txid DESC
            LIMIT 1
          ) p ON e.kaspa_txid IS NULL
          WHERE w.address = decode('{address}', 'hex')
        ),
        final_entry_rows AS (
          SELECT
            encode(e.kaspa_txid, 'hex') AS kaspa_txid,
            e.amount_sompi,
            e.created_at,
            NULL::timestamptz AS promote_after,
            NULL::bigint AS l2_block_num,
            NULL::integer AS l2_withdrawal_idx,
            NULL::text AS withdrawal_index,
            NULL::bigint AS amount_gwei,
            'final' AS provenance_status,
            'entry' AS row_kind
          FROM kaspa_entries e
          LEFT JOIN LATERAL (
            SELECT true AS matched
            FROM l2_withdrawals w
            WHERE w.index_le = substring(e.kaspa_txid FROM 25 FOR 8)
              AND w.address = e.recipient
              AND w.amount_sompi = e.amount_sompi
            LIMIT 1
          ) w ON true
          WHERE e.recipient = decode('{address}', 'hex')
            AND w.matched IS NULL
        ),
        pending_entry_rows AS (
          SELECT
            encode(p.kaspa_txid, 'hex') AS kaspa_txid,
            p.amount_sompi,
            p.accepted_at AS created_at,
            p.promote_after,
            NULL::bigint AS l2_block_num,
            NULL::integer AS l2_withdrawal_idx,
            NULL::text AS withdrawal_index,
            NULL::bigint AS amount_gwei,
            'pending' AS provenance_status,
            'entry' AS row_kind
          FROM kaspa_pending_entries p
          LEFT JOIN LATERAL (
            SELECT true AS matched
            FROM l2_withdrawals w
            WHERE w.index_le = substring(p.kaspa_txid FROM 25 FOR 8)
              AND w.address = p.recipient
              AND w.amount_sompi = p.amount_sompi
            LIMIT 1
          ) w ON true
          WHERE p.recipient = decode('{address}', 'hex')
            AND w.matched IS NULL
        )
        SELECT
          kaspa_txid,
          amount_sompi,
          created_at,
          promote_after,
          l2_block_num,
          l2_withdrawal_idx,
          withdrawal_index,
          amount_gwei,
          provenance_status,
          row_kind
        FROM (
          SELECT * FROM withdrawal_rows
          UNION ALL
          SELECT * FROM final_entry_rows
          UNION ALL
          SELECT * FROM pending_entry_rows
        ) rows
        ORDER BY l2_block_num DESC NULLS LAST, created_at DESC NULLS LAST, kaspa_txid DESC NULLS LAST
        LIMIT {page_size}
        OFFSET {offset}
        "#,
    ),
    (
        "contract_recent_logs",
        r#"
        SELECT
          block_num,
          block_timestamp,
          log_idx,
          encode(tx_hash, 'hex') AS tx_hash,
          encode(topic0, 'hex') AS topic0
        FROM logs
        WHERE address = decode('{address}', 'hex')
        ORDER BY block_num DESC, log_idx DESC
        LIMIT 12
        "#,
    ),
    (
        "token_summary",
        r#"
        SELECT
          (SELECT COUNT(*) FROM logs WHERE address = decode('{address}', 'hex') AND topic0 = decode('{transfer_topic}', 'hex')) AS transfer_count,
          (SELECT COUNT(*) FROM logs WHERE address = decode('{address}', 'hex') AND topic0 = decode('{approval_topic}', 'hex')) AS approval_count,
          (SELECT COUNT(*) FROM (
            SELECT DISTINCT topic1 FROM logs WHERE address = decode('{address}', 'hex') AND topic0 = decode('{transfer_topic}', 'hex') AND topic1 IS NOT NULL
            UNION
            SELECT DISTINCT topic2 FROM logs WHERE address = decode('{address}', 'hex') AND topic0 = decode('{transfer_topic}', 'hex') AND topic2 IS NOT NULL
          ) AS token_participants) AS participant_count
        "#,
    ),
];

/// The statement for `name` with `params` written in. A value is written only
/// in canonical form (a decimal integer, or lowercase hex of the exact length),
/// so it cannot change the statement.
pub fn render(name: &str, params: &NamedParams) -> Result<String, &'static str> {
    let (_, sql) = QUERIES
        .iter()
        .find(|(n, _)| *n == name)
        .ok_or("Unknown explorer query")?;
    let mut sql = (*sql).to_string();
    if sql.contains("{block}") {
        let block = params
            .block
            .filter(|b| i64::try_from(*b).is_ok())
            .ok_or("block must be a block number")?;
        sql = sql.replace("{block}", &block.to_string());
    }
    if sql.contains("{tx}") {
        let tx = hex(params.tx.as_deref(), 32).ok_or("tx must be a 32-byte hex hash")?;
        sql = sql.replace("{tx}", &tx);
    }
    if sql.contains("{address") {
        let address =
            hex(params.address.as_deref(), 20).ok_or("address must be a 20-byte hex address")?;
        sql = sql
            .replace("{address_topic}", &format!("{address:0>64}"))
            .replace("{address}", &address);
    }
    if sql.contains("{offset}") {
        let page = params.page.unwrap_or(1);
        if !(1..=MAX_PAGE).contains(&page) {
            return Err("page must be between 1 and 1000");
        }
        sql = sql.replace("{offset}", &((page - 1) * PAGE_SIZE).to_string());
    }
    Ok(sql
        .replace("{page_size}", &PAGE_SIZE.to_string())
        .replace("{transfer_topic}", super::explorer_api::TRANSFER_TOPIC)
        .replace("{approval_topic}", super::explorer_api::APPROVAL_TOPIC))
}

/// `bytes` bytes of hex, with or without `0x`, as lowercase hex without it.
fn hex(value: Option<&str>, bytes: usize) -> Option<String> {
    let value = value?;
    let body = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    (body.len() == bytes * 2 && body.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| body.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP_JS: &str = include_str!("explorer/app.js");

    fn sample() -> NamedParams {
        NamedParams {
            chain_id: Some(1),
            block: Some(123),
            tx: Some(format!("0x{}", "AB".repeat(32))),
            address: Some("Cd".repeat(20)),
            page: Some(3),
        }
    }

    #[test]
    fn every_query_passes_the_public_sql_filter() {
        assert!(!QUERIES.is_empty());
        for (name, _) in QUERIES {
            let sql = render(name, &sample()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(!sql.contains('{') && !sql.contains('}'), "{name}: {sql}");
            crate::service::finalize_public_sql_postgres(&sql, &[], crate::query::HARD_LIMIT_MAX)
                .unwrap_or_else(|e| panic!("{name}: {e}\n{sql}"));
        }
    }

    #[test]
    fn values_are_written_in_one_canonical_form() {
        let sql = render("tx", &sample()).unwrap();
        assert!(
            sql.contains(&format!("decode('{}', 'hex')", "ab".repeat(32))),
            "{sql}"
        );
        let sql = render("address_logs", &sample()).unwrap();
        let address = "cd".repeat(20);
        assert!(
            sql.contains(&format!("decode('{address}', 'hex')")),
            "{sql}"
        );
        assert!(
            sql.contains(&format!("decode('{:0>64}', 'hex')", address)),
            "{sql}"
        );
        assert!(sql.contains(&format!("OFFSET {}", 2 * PAGE_SIZE)), "{sql}");
        let sql = render(
            "block_txs",
            &NamedParams {
                page: None,
                ..sample()
            },
        )
        .unwrap();
        assert!(
            sql.contains("OFFSET 0") && sql.contains("block_num = 123"),
            "{sql}"
        );
    }

    #[test]
    fn values_are_checked_before_they_reach_the_statement() {
        let bad = [
            ("no_such_query", sample()),
            (
                "tx",
                NamedParams {
                    tx: None,
                    ..sample()
                },
            ),
            (
                "tx",
                NamedParams {
                    tx: Some("ab".repeat(31)),
                    ..sample()
                },
            ),
            (
                "tx",
                NamedParams {
                    tx: Some(format!("0x{}'", "a".repeat(63))),
                    ..sample()
                },
            ),
            (
                "tx",
                NamedParams {
                    tx: Some(format!("0x0x{}", "a".repeat(62))),
                    ..sample()
                },
            ),
            (
                "address_summary",
                NamedParams {
                    address: None,
                    ..sample()
                },
            ),
            (
                "address_summary",
                NamedParams {
                    address: Some("g".repeat(40)),
                    ..sample()
                },
            ),
            (
                "block",
                NamedParams {
                    block: None,
                    ..sample()
                },
            ),
            (
                "block",
                NamedParams {
                    block: Some(i64::MAX as u64 + 1),
                    ..sample()
                },
            ),
            (
                "blocks_page",
                NamedParams {
                    page: Some(0),
                    ..sample()
                },
            ),
            (
                "blocks_page",
                NamedParams {
                    page: Some(MAX_PAGE + 1),
                    ..sample()
                },
            ),
        ];
        for (name, params) in bad {
            assert!(render(name, &params).is_err(), "{name} {params:?}");
        }
        assert!(
            render(
                "blocks_page",
                &NamedParams {
                    page: Some(MAX_PAGE),
                    ..sample()
                }
            )
            .is_ok()
        );
    }

    #[test]
    fn deep_pages_are_refused() {
        // Postgres reads and skips every row before the page: about 2 s at
        // page 1000 of the transaction list on production, growing linearly.
        assert!(
            render(
                "txs_page",
                &NamedParams {
                    page: Some(1000),
                    ..sample()
                }
            )
            .is_ok()
        );
        assert!(
            render(
                "txs_page",
                &NamedParams {
                    page: Some(1001),
                    ..sample()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn the_page_uses_these_queries_and_no_other_sql() {
        assert!(!APP_JS.contains("runQuery("), "the page still sends SQL");
        assert!(!APP_JS.contains("/query?"), "the page still calls /query");
        let used: std::collections::BTreeSet<&str> = APP_JS
            .split("runNamed(\"")
            .skip(1)
            .map(|rest| &rest[..rest.find('"').unwrap()])
            .collect();
        let served: std::collections::BTreeSet<&str> = QUERIES.iter().map(|(n, _)| *n).collect();
        assert_eq!(used, served);
    }

    #[test]
    fn the_page_size_matches_the_page() {
        assert!(APP_JS.contains(&format!("const PAGE_SIZE = {PAGE_SIZE};")));
    }
}
