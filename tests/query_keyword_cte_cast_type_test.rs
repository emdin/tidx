//! Two ways a public query still ran something other than what the filter
//! thought it approved (2026-12-17):
//!
//! - PostgreSQL evaluates `current_user`, `system_user` and similar words as a
//!   function wherever they appear unquoted, a FROM clause included. A CTE
//!   named `"current_user"` made the filter read `FROM current_user` as that
//!   CTE, while the database returned the session's role.
//! - A cast to a type the parser does not model keeps its modifiers as raw
//!   text and writes them back without their quotes: `CAST(1 AS foo('x'))`
//!   reached the database as `CAST(1 AS foo(x))`. Such casts also name any
//!   table's row type. No `/query` client used one.
//!
//! No database is needed: everything here stops before a connection.

use tidx::clickhouse::ClickHouseEngine;
use tidx::query::QueryRejected;
use tidx::service::finalize_public_sql_postgres;

fn postgres(sql: &str) -> anyhow::Result<String> {
    finalize_public_sql_postgres(sql, &[], 100).map(|(sql, _)| sql)
}

fn clickhouse(sql: &str) -> anyhow::Result<String> {
    ClickHouseEngine::prepare_public_sql(sql, &[], 100).map(|(sql, _)| sql)
}

fn refused_on_both(sql: &str) {
    for (engine, result) in [("postgres", postgres(sql)), ("clickhouse", clickhouse(sql))] {
        match result {
            Ok(out) => panic!("{engine} must refuse {sql:?}, would run {out:?}"),
            Err(e) => assert!(
                e.downcast_ref::<QueryRejected>().is_some(),
                "{engine} {sql:?} must be a filter refusal, got {e}"
            ),
        }
    }
}

const KEYWORD_CTES: &[&str] = &[
    "WITH \"current_user\" AS (SELECT 1 AS x) SELECT * FROM current_user",
    "WITH \"system_user\" AS (SELECT 1 AS x) SELECT * FROM system_user",
    "WITH \"session_user\" AS (SELECT 1 AS x) SELECT * FROM session_user",
    "WITH \"current_catalog\" AS (SELECT 1 AS x) SELECT * FROM current_catalog",
    "WITH \"current_schema\" AS (SELECT 1 AS x) SELECT * FROM current_schema",
    "WITH \"current_role\" AS (SELECT 1 AS x) SELECT * FROM current_role",
    "WITH \"user\" AS (SELECT 1 AS x) SELECT * FROM user",
    "WITH \"localtimestamp\" AS (SELECT 1 AS x) SELECT * FROM localtimestamp",
    "WITH current_user AS (SELECT 1 AS x) SELECT * FROM current_user",
    "WITH \"CURRENT_USER\" AS (SELECT 1 AS x) SELECT * FROM current_user",
    "WITH \"current_user\" AS (SELECT 1 AS x) SELECT b.num FROM blocks b JOIN current_user c ON true",
    "SELECT * FROM (WITH \"current_user\" AS (SELECT 1 AS x) SELECT * FROM current_user) s",
    "WITH a AS (WITH \"system_user\" AS (SELECT 1 AS x) SELECT * FROM system_user) SELECT * FROM a",
];

#[test]
fn a_cte_cannot_take_the_name_of_a_keyword_postgres_evaluates() {
    for sql in KEYWORD_CTES {
        refused_on_both(sql);
    }
}

const UNMODELED_CASTS: &[&str] = &[
    "SELECT CAST(1 AS foo('x')) AS z",
    "SELECT CAST(1 AS foo(x)) AS z",
    "SELECT 1::foo AS z",
    "SELECT 1::pg_catalog.varchar(10) AS z",
    "SELECT CAST(NULL AS public.blocks) AS r",
    "SELECT CAST(NULL AS blocks) AS r",
    "SELECT '10.0.0.1'::inet AS z",
    "SELECT inet '10.0.0.1' AS z",
    "SELECT 1::oid AS z",
    "SELECT ARRAY[1]::foo[] AS z",
    "SELECT CAST(NULL AS Nullable(foo)) AS z",
    "SELECT CAST(NULL AS Decimal256(x)) AS z",
    "SELECT CAST(NULL AS Decimal256(10, 2)) AS z",
    "SELECT CAST(NULL AS AggregateFunction(sum, UInt64)) AS z",
];

#[test]
fn casts_only_to_types_the_filter_models() {
    for sql in UNMODELED_CASTS {
        refused_on_both(sql);
    }
}

/// It names the type but does not echo the modifiers, which are raw text.
#[test]
fn the_refusal_names_the_type() {
    let err = postgres("SELECT CAST(NULL AS public.blocks) AS r")
        .unwrap_err()
        .to_string();
    assert!(err.contains("'public.blocks'"), "{err}");
    let err = postgres("SELECT ARRAY[1]::foo('a), 2 AS b --')[] AS z")
        .unwrap_err()
        .to_string();
    assert!(err.contains("'foo'") && !err.contains("AS b"), "{err}");
}

/// What the explorer, sentinel and the other clients cast to.
#[test]
fn ordinary_casts_still_work() {
    for sql in [
        "SELECT 1::bigint AS a, 2::integer AS b, 3::text AS c",
        "SELECT now()::timestamptz AS t",
        "SELECT 1::numeric(10, 2) AS x, 1::varchar(10) AS y, CAST(1 AS DECIMAL(76, 0)) AS z",
        "SELECT '\\x00'::bytea AS b, '{}'::jsonb AS j, NULL::uuid AS u",
        "SELECT ARRAY[1, 2]::int8[] AS a",
        "SELECT 1 AS current_user FROM blocks",
        "WITH c AS (SELECT num FROM blocks LIMIT 5) SELECT count(*) AS n FROM c",
    ] {
        postgres(sql).unwrap_or_else(|e| panic!("postgres {sql}: {e}"));
    }
    for sql in [
        "SELECT CAST(1 AS UInt8) AS a, CAST(1 AS UInt256) AS b, CAST(1 AS Int256) AS c",
        "SELECT CAST(1 AS Decimal(76, 0)) AS x",
        "SELECT CAST(NULL AS Decimal256(10)) AS x",
        "SELECT CAST(NULL AS Nullable(String)) AS x",
        "SELECT CAST('a' AS LowCardinality(String)) AS x",
        "SELECT CAST('a' AS FixedString(3)) AS x",
        "SELECT CAST(1 AS DateTime64(3, 'UTC')) AS t",
    ] {
        clickhouse(sql).unwrap_or_else(|e| panic!("clickhouse {sql}: {e}"));
    }
}
