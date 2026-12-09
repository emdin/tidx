//! Postgres errors must not tell a `/query` caller which relations exist.
//!
//! 2026-12-09 incident: a caller slipped catalog names past the validator and
//! read the answers off the error text. Postgres says "permission denied for
//! table x" when x exists and "relation x does not exist" when it doesn't, so
//! the two errors map out every table and schema in the database. `/query` now
//! gives both the same text; errors about the caller's own SQL (columns,
//! aliases, syntax) keep Postgres's message.

mod common;

use common::testdb::TestDb;
use serial_test::serial;
use tidx::service::{NOT_READABLE, QueryOptions, execute_query_postgres};

/// A schema the validator accepts (`tidx_<id>`) that `tidx_query` may not use.
const DENIED_SCHEMA: &str = "tidx_424242";
/// The same shape of name, never created.
const MISSING_SCHEMA: &str = "tidx_434343";

async fn public_error(db: &TestDb, sql: &str) -> String {
    let err = execute_query_postgres(&db.pool, sql, &[], &QueryOptions::default())
        .await
        .expect_err(&format!("must fail: {sql}"));
    err.to_string()
}

#[tokio::test]
#[serial(db)]
async fn denied_and_missing_relations_read_the_same() {
    let db = TestDb::empty().await;
    let conn = db.pool.get().await.expect("pool");
    conn.batch_execute(&format!(
        "DROP SCHEMA IF EXISTS {DENIED_SCHEMA} CASCADE; DROP SCHEMA IF EXISTS {MISSING_SCHEMA} CASCADE; \
         CREATE SCHEMA {DENIED_SCHEMA}; CREATE TABLE {DENIED_SCHEMA}.blocks (num bigint);"
    ))
    .await
    .expect("setup");

    let denied = public_error(&db, &format!("SELECT num FROM {DENIED_SCHEMA}.blocks")).await;
    let missing = public_error(&db, &format!("SELECT num FROM {MISSING_SCHEMA}.blocks")).await;

    conn.batch_execute(&format!("DROP SCHEMA {DENIED_SCHEMA} CASCADE"))
        .await
        .expect("cleanup");

    assert_eq!(
        denied, missing,
        "the error text tells an existing schema from a missing one"
    );
    assert_eq!(denied, NOT_READABLE);
    for text in [&denied, &missing] {
        assert!(
            !text.contains("tidx_4"),
            "the error names the schema: {text}"
        );
    }
}

#[tokio::test]
#[serial(db)]
async fn mistakes_in_the_callers_own_sql_keep_their_message() {
    let db = TestDb::empty().await;
    let cases = [
        ("SELECT no_such_column FROM blocks", "no_such_column"),
        ("SELECT b.num FROM blocks", "missing FROM-clause entry"),
        (
            "SELECT num FROM blocks WHERE num = 'abc'",
            "invalid input syntax",
        ),
    ];
    for (sql, expected) in cases {
        let text = public_error(&db, sql).await;
        assert_ne!(text, NOT_READABLE, "{sql}");
        assert!(text.contains(expected), "{sql}: {text}");
    }
}
