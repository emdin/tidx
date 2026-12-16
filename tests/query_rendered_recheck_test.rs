//! What public `/query` finally runs must be what its filter approved.
//!
//! The filter checks the caller's SQL; the server then rewrites it (row limit,
//! hex literals) and sends the re-rendered text. sqlparser writes a type
//! modifier given as a string or a quoted name back out verbatim, so
//! `1::foo('<text>')` sent <text> to the database as SQL (2026-12-16). No
//! database is needed: everything here stops before a connection.

use tidx::api::tables_metadata;
use tidx::clickhouse::ClickHouseEngine;
use tidx::query::{recheck_rewritten_sql, QueryRejected, SqlEngine, HARD_LIMIT_CLICKHOUSE};
use tidx::service::finalize_public_sql_postgres;

fn postgres(sql: &str) -> anyhow::Result<String> {
    finalize_public_sql_postgres(sql, &[], 100).map(|(sql, _)| sql)
}

fn clickhouse(sql: &str) -> anyhow::Result<String> {
    ClickHouseEngine::prepare_public_sql(sql, &[], 100).map(|(sql, _)| sql)
}

/// Each would have run its second column (or more) unchecked.
const TYPE_MODIFIER_TEXT: &[&str] = &[
    "SELECT 1::pg_catalog.varchar('10), pg_sleep(1) IS NULL AS s --') AS z",
    "SELECT CAST(1 AS pg_catalog.varchar('10), 2 AS b --')) AS z",
    "SELECT 1::foo(''''') , pg_read_file(''/etc/passwd'') AS leak --') AS z",
    "SELECT 1::foo(\"x\"\" , 2 AS b --\") AS z",
    "SELECT CAST(NULL AS Nullable('String), 2 AS b --')) AS z",
];

#[test]
fn a_type_modifier_cannot_carry_sql_on_either_engine() {
    for sql in TYPE_MODIFIER_TEXT {
        let pg = postgres(sql);
        assert!(pg.is_err(), "postgres must refuse {sql:?}, would run {pg:?}");
        let ch = clickhouse(sql);
        assert!(ch.is_err(), "clickhouse must refuse {sql:?}, would run {ch:?}");
    }
}

/// `_regclass` is the array of `regclass`: its elements are looked up in the
/// system catalogs the same way, whatever the table allowlist says.
const ARRAY_OF_CATALOG_LOOKUP_TYPES: &[&str] = &[
    "SELECT 'pg_class'::_regclass AS r",
    "SELECT '{pg_read_file}'::_regproc AS f",
    "SELECT CAST('pg_class' AS _regclass)::text AS t",
    "SELECT '{pg_class}'::pg_catalog._regclass AS t",
    "SELECT _regprocedure '{pg_read_file(text)}' AS t",
    "SELECT 'x'::\"_regclass\" AS t",
    "SELECT ((ARRAY['pg_read_file']::_regproc)[1])::text AS f",
];

#[test]
fn array_spellings_of_reg_types_are_refused_on_both_engines() {
    for sql in ARRAY_OF_CATALOG_LOOKUP_TYPES {
        assert!(postgres(sql).is_err(), "postgres must refuse {sql}");
        assert!(clickhouse(sql).is_err(), "clickhouse must refuse {sql}");
    }
}

#[test]
fn refusals_count_as_filter_refusals() {
    for sql in [TYPE_MODIFIER_TEXT[0], ARRAY_OF_CATALOG_LOOKUP_TYPES[0]] {
        let err = postgres(sql).unwrap_err();
        assert!(err.downcast_ref::<QueryRejected>().is_some(), "postgres {sql}: {err}");
        let err = clickhouse(sql).unwrap_err();
        assert!(err.downcast_ref::<QueryRejected>().is_some(), "clickhouse {sql}: {err}");
    }
}

#[test]
fn numeric_and_named_type_modifiers_still_work() {
    for sql in [
        "SELECT 1::numeric(10, 2) AS x",
        "SELECT 1::varchar(10) AS x",
        "SELECT CAST(1 AS DECIMAL(76, 0)) AS x",
        "SELECT 1::pg_catalog.varchar(10) AS x",
    ] {
        postgres(sql).unwrap_or_else(|e| panic!("postgres {sql}: {e}"));
    }
    for sql in [
        "SELECT CAST(1 AS UInt8) AS x",
        "SELECT CAST(1 AS Decimal(76, 0)) AS x",
        "SELECT CAST(NULL AS Nullable(String)) AS x",
        "SELECT CAST('a' AS FixedString(3)) AS x",
    ] {
        clickhouse(sql).unwrap_or_else(|e| panic!("clickhouse {sql}: {e}"));
    }
}

/// Comments, line breaks and quoting in the caller's text are fine: the
/// rewrite drops comments, and the final check sees the rewritten text.
#[test]
fn ordinary_queries_survive_the_final_check() {
    let hash = format!("0x{}", "AB".repeat(32));
    for sql in [
        "SELECT 1 AS a --c\r, 2 AS b".to_string(),
        "SELECT 1 AS a /* note */, 2 AS b".to_string(),
        "SELECT 'a''b' AS x, 'a\rb' AS y".to_string(),
        "select num,\n  hash\nfrom blocks\norder by num desc\nlimit 5".to_string(),
        format!("SELECT num FROM blocks WHERE hash = '{hash}'"),
        "WITH x AS (SELECT num FROM blocks LIMIT 10) SELECT count(*) AS c FROM x".to_string(),
    ] {
        postgres(&sql).unwrap_or_else(|e| panic!("postgres {sql:?}: {e}"));
        clickhouse(&sql).unwrap_or_else(|e| panic!("clickhouse {sql:?}: {e}"));
    }
}

/// The hex rewrite is part of what runs, so ClickHouse's final text has it.
#[test]
fn clickhouse_final_text_has_the_hex_literals_folded() {
    let sql = format!("SELECT num FROM blocks WHERE hash = '0x{}'", "AB".repeat(32));
    let out = clickhouse(&sql).unwrap();
    assert!(out.contains(&format!("'0x{}'", "ab".repeat(32))), "{out}");
}

#[test]
fn final_check_refuses_what_the_renderer_never_writes() {
    use SqlEngine::{ClickHouse, Postgres};
    for (sql, engine) in [
        ("SELECT 1 AS a -- x\n LIMIT 101", Postgres),
        ("SELECT 1 AS a /* x */ LIMIT 101", Postgres),
        ("SELECT 1 AS a --\r, 2 AS b LIMIT 101", Postgres),
        ("SELECT 1 AS a, pg_sleep(1) IS NULL AS s LIMIT 101", Postgres),
        ("SELECT 1 AS a; SELECT 2 AS b", Postgres),
        ("SELECT E'\\x41' AS a LIMIT 101", Postgres),
        ("SELECT num FROM pg_class LIMIT 101", Postgres),
        ("SELECT 1 AS a FROM system.one LIMIT 101", ClickHouse),
        ("SELECT 'a\\'b' AS a LIMIT 101", ClickHouse),
        ("SELECT 1 AS a # x\n LIMIT 101", ClickHouse),
    ] {
        assert!(
            recheck_rewritten_sql(sql, engine, 100).is_err(),
            "{engine:?} must refuse {sql:?}"
        );
    }
}

#[test]
fn final_check_allows_the_one_extra_row_the_server_asks_for() {
    for engine in [SqlEngine::Postgres, SqlEngine::ClickHouse] {
        recheck_rewritten_sql("SELECT num FROM blocks LIMIT 101", engine, 100)
            .unwrap_or_else(|e| panic!("{engine:?}: {e}"));
        assert!(recheck_rewritten_sql("SELECT num FROM blocks LIMIT 102", engine, 100).is_err());
    }
}

/// Everything `/tables` publishes as an example must still run after the
/// final check, on every engine its table lists.
#[test]
fn every_published_example_survives_the_final_check() {
    let mut failing = Vec::new();
    for t in tables_metadata() {
        for e in &t.examples {
            let sigs: Vec<&str> = e.signature.into_iter().collect();
            for engine in &t.engines {
                let checked = match *engine {
                    "clickhouse" => {
                        ClickHouseEngine::prepare_public_sql(e.sql, &sigs, HARD_LIMIT_CLICKHOUSE)
                            .map(|_| ())
                    }
                    _ => finalize_public_sql_postgres(e.sql, &sigs, 100).map(|_| ()),
                };
                if let Err(err) = checked {
                    failing.push(format!("{} / {} on {engine}: {err}", t.name, e.description));
                }
            }
        }
    }
    assert!(failing.is_empty(), "published examples the final check refuses: {failing:#?}");
}
