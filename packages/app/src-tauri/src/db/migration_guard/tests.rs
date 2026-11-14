use std::borrow::Cow;

use sqlx::migrate::{MigrateError, Migration, MigrationType, Migrator};
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::{Row, SqlitePool};

use super::{retired_47, run, CHECK_FAILED_PREFIX, HISTORY_MISMATCH_PREFIX, NEWER_DATABASE_PREFIX};
use crate::error::AppError;

fn current_migrator() -> Migrator {
    sqlx::migrate!("./src/db/migrations")
}

fn through(version: i64) -> Migrator {
    Migrator {
        migrations: Cow::Owned(
            current_migrator()
                .iter()
                .filter(|migration| migration.version <= version)
                .cloned()
                .collect(),
        ),
        ..Migrator::DEFAULT
    }
}

async fn empty_pool() -> SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap()
}

async fn old_database() -> SqlitePool {
    let pool = empty_pool().await;
    // Arrange old databases through SQLx itself, independently of the guard.
    through(62).run(&pool).await.unwrap();
    seed_user_data(&pool).await;
    pool
}

async fn historical_47_database() -> SqlitePool {
    let pool = empty_pool().await;
    let mut migrations = through(62).migrations.into_owned();
    migrations.push(retired_47());
    migrations.sort_by_key(|migration| migration.version);
    Migrator {
        migrations: Cow::Owned(migrations),
        ..Migrator::DEFAULT
    }
    .run(&pool)
    .await
    .unwrap();
    seed_user_data(&pool).await;
    sqlx::query("UPDATE agents SET emoji = 'legacy-avatar' WHERE id = 'migration-agent'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE _sqlx_migrations
         SET installed_on = '2026-08-16 01:02:03', execution_time = 4700123
         WHERE version = 47",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool
}

async fn seed_user_data(pool: &SqlitePool) {
    sqlx::raw_sql(
        "INSERT INTO agents (id, name, provider, model, api_key_ref)
         VALUES ('migration-agent', '保留的 Agent', 'custom', 'fixture-model', 'fixture-slot');
         INSERT INTO conversations (id, agent_id, title)
         VALUES ('migration-conversation', 'migration-agent', '保留的会话');
         INSERT INTO messages (id, conversation_id, role, content)
         VALUES ('migration-message', 'migration-conversation', 'user', '保留的消息');",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn assert_user_data_preserved(pool: &SqlitePool) {
    let data: (String, String, String) = sqlx::query_as(
        "SELECT a.name, c.title, m.content
         FROM agents a
         JOIN conversations c ON c.agent_id = a.id
         JOIN messages m ON m.conversation_id = c.id
         WHERE m.id = 'migration-message'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        data,
        (
            "保留的 Agent".to_owned(),
            "保留的会话".to_owned(),
            "保留的消息".to_owned(),
        )
    );
}

async fn has_column(pool: &SqlitePool, name: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo('agents') WHERE name = ?)")
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

type HistoryRow = (i64, String, String, bool, Vec<u8>, i64);

async fn history(pool: &SqlitePool) -> Vec<HistoryRow> {
    sqlx::query_as(
        "SELECT version, description, CAST(installed_on AS TEXT), success, checksum, execution_time
         FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

#[derive(Debug, PartialEq, Eq)]
struct DatabaseSnapshot {
    schema: Vec<(String, String, String, String)>,
    tables: Vec<(String, Vec<Vec<String>>)>,
}

fn quoted_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Compare all schema objects and all table values, including every migration
/// metadata field and SQLite's own sequence table. No production database is read.
async fn snapshot(pool: &SqlitePool) -> DatabaseSnapshot {
    let schema = sqlx::query_as(
        "SELECT type, name, tbl_name, COALESCE(sql, '') FROM sqlite_master ORDER BY type, name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let table_names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(pool)
            .await
            .unwrap();
    let mut tables = Vec::new();
    for table in table_names {
        let columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_xinfo(?) ORDER BY cid")
                .bind(&table)
                .fetch_all(pool)
                .await
                .unwrap();
        let projection = columns
            .iter()
            .map(|name| format!("quote({})", quoted_identifier(name)))
            .collect::<Vec<_>>()
            .join(", ");
        let query = format!("SELECT {projection} FROM {}", quoted_identifier(&table));
        let rows = sqlx::query(&query).fetch_all(pool).await.unwrap();
        let mut values: Vec<Vec<String>> = rows
            .iter()
            .map(|row| {
                (0..columns.len())
                    .map(|index| row.get::<String, _>(index))
                    .collect()
            })
            .collect();
        values.sort();
        tables.push((table, values));
    }
    DatabaseSnapshot { schema, tables }
}

fn assert_validation_prefix(error: AppError, prefix: &str) {
    match error {
        AppError::Validation(message) => assert!(
            message.starts_with(prefix),
            "expected {prefix:?}, received {message:?}"
        ),
        other => panic!("expected a classified startup error, received {other:?}"),
    }
}

async fn register_47(pool: &SqlitePool, checksum: &[u8]) {
    sqlx::query(
        "INSERT INTO _sqlx_migrations
           (version, description, installed_on, success, checksum, execution_time)
         VALUES (47, 'agent emoji', '2026-08-16 01:02:03', 1, ?, 4700123)",
    )
    .bind(checksum)
    .execute(pool)
    .await
    .unwrap();
}

#[test]
fn retired_47_source_bytes_match_the_verified_historical_checksum() {
    let migration = retired_47();
    let checksum = migration
        .checksum
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    assert_eq!(
        checksum,
        "702f3f6b5244bde4f215f2207320d2a570475359af22a6e6a0eccede01c51487cebd2e4a3d6fa49c66b7f81c7fab906e"
    );
    assert!(!migration.sql.as_bytes().contains(&b'\r'));
    assert_eq!(migration.version, 47);
}

#[tokio::test]
async fn fresh_install_is_complete_and_a_second_run_is_idempotent() {
    let pool = empty_pool().await;
    let migrator = current_migrator();
    run(&pool, &migrator).await.unwrap();
    assert!(has_column(&pool, "config_dir").await);
    assert!(!has_column(&pool, "emoji").await);
    let applied = history(&pool).await;
    let expected: Vec<_> = migrator.iter().map(|migration| migration.version).collect();
    assert_eq!(
        applied.iter().map(|row| row.0).collect::<Vec<_>>(),
        expected
    );
    assert!(applied.iter().all(|row| row.3));
    seed_user_data(&pool).await;
    let before = snapshot(&pool).await;

    run(&pool, &migrator).await.unwrap();

    assert_eq!(snapshot(&pool).await, before);
}

#[tokio::test]
async fn a_real_version_62_database_upgrades_without_rewriting_its_history() {
    let pool = old_database().await;
    assert!(!has_column(&pool, "config_dir").await);
    let before = history(&pool).await;

    run(&pool, &current_migrator()).await.unwrap();

    assert!(has_column(&pool, "config_dir").await);
    let after = history(&pool).await;
    assert_eq!(&after[..before.len()], before.as_slice());
    assert_eq!(after.len(), current_migrator().iter().count());
    assert!(after.iter().any(|row| row.0 == 63));
    assert_user_data_preserved(&pool).await;
}

#[tokio::test]
async fn an_older_program_cannot_erase_newer_history_and_the_newer_program_can_reopen() {
    let pool = old_database().await;
    let latest = current_migrator();
    run(&pool, &latest).await.unwrap();
    sqlx::query(
        "UPDATE agents SET config_dir = '/fixture/configs/agent' WHERE id = 'migration-agent'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = snapshot(&pool).await;

    let error = run(&pool, &through(62)).await.unwrap_err();

    assert_validation_prefix(error, NEWER_DATABASE_PREFIX);
    assert_eq!(snapshot(&pool).await, before);
    run(&pool, &latest).await.unwrap();
    assert_eq!(snapshot(&pool).await, before);
    assert!(history(&pool).await.iter().any(|row| row.0 == 63));
    assert_user_data_preserved(&pool).await;
}

#[tokio::test]
async fn unknown_checksum_24_is_rejected_without_overwriting_any_history() {
    let pool = old_database().await;
    sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = 24")
        .execute(&pool)
        .await
        .unwrap();
    let before = snapshot(&pool).await;

    let error = run(&pool, &current_migrator()).await.unwrap_err();

    assert_validation_prefix(error, HISTORY_MISMATCH_PREFIX);
    assert_eq!(snapshot(&pool).await, before);
    assert!(!has_column(&pool, "config_dir").await);
}

#[tokio::test]
async fn an_unknown_missing_47_record_is_rejected_without_deleting_it() {
    let pool = old_database().await;
    register_47(&pool, &[0]).await;
    let before = snapshot(&pool).await;

    let error = run(&pool, &current_migrator()).await.unwrap_err();

    assert_validation_prefix(error, HISTORY_MISMATCH_PREFIX);
    assert_eq!(snapshot(&pool).await, before);
    let registered = history(&pool).await;
    assert_eq!(
        registered.iter().find(|row| row.0 == 47).unwrap().4,
        vec![0]
    );
}

#[tokio::test]
async fn a_dirty_migration_record_is_rejected_without_marking_it_successful() {
    // SQLite BOOLEAN has integer storage: nonzero is not sufficient evidence
    // of a valid SQLx success marker. Only the exact value 1 may be accepted.
    for success in [0_i64, 2, -1] {
        let pool = old_database().await;
        sqlx::query("UPDATE _sqlx_migrations SET success = ? WHERE version = 24")
            .bind(success)
            .execute(&pool)
            .await
            .unwrap();
        let before = snapshot(&pool).await;

        let error = run(&pool, &current_migrator()).await.unwrap_err();

        assert_validation_prefix(error, HISTORY_MISMATCH_PREFIX);
        assert_eq!(snapshot(&pool).await, before, "success marker: {success}");
    }
}

#[tokio::test]
async fn an_unreadable_history_table_is_a_check_failure_not_an_empty_history() {
    let pool = empty_pool().await;
    sqlx::raw_sql(
        "CREATE TABLE _sqlx_migrations (version INTEGER PRIMARY KEY, evidence TEXT);
         INSERT INTO _sqlx_migrations VALUES (24, 'keep malformed history');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = snapshot(&pool).await;

    let error = run(&pool, &current_migrator()).await.unwrap_err();

    assert_validation_prefix(error, CHECK_FAILED_PREFIX);
    assert_eq!(snapshot(&pool).await, before);
}

#[tokio::test]
async fn the_exact_historical_47_is_preserved_without_replaying_its_sql() {
    let pool = historical_47_database().await;
    let before = history(&pool).await;
    let expected_47 = before.iter().find(|row| row.0 == 47).unwrap().clone();

    // Replaying the original ALTER TABLE would fail with a duplicate column.
    run(&pool, &current_migrator()).await.unwrap();

    let after = history(&pool).await;
    assert_eq!(&after[..before.len()], before.as_slice());
    assert_eq!(after.iter().find(|row| row.0 == 47), Some(&expected_47));
    assert!(has_column(&pool, "config_dir").await);
    let emoji: String = sqlx::query_scalar("SELECT emoji FROM agents WHERE id = 'migration-agent'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(emoji, "legacy-avatar");
    assert_user_data_preserved(&pool).await;
    let upgraded = snapshot(&pool).await;
    run(&pool, &current_migrator()).await.unwrap();
    assert_eq!(snapshot(&pool).await, upgraded);
}

#[tokio::test]
async fn a_matching_emoji_column_does_not_allow_a_forged_47_checksum() {
    let pool = historical_47_database().await;
    let mut forged = retired_47().checksum.into_owned();
    forged[0] ^= 1;
    sqlx::query("UPDATE _sqlx_migrations SET checksum = ? WHERE version = 47")
        .bind(forged)
        .execute(&pool)
        .await
        .unwrap();
    let before = snapshot(&pool).await;

    let error = run(&pool, &current_migrator()).await.unwrap_err();

    assert_validation_prefix(error, HISTORY_MISMATCH_PREFIX);
    assert_eq!(snapshot(&pool).await, before);
}

#[tokio::test]
async fn the_known_47_checksum_requires_the_exact_compatible_column_shape() {
    for altered_column in [
        None,
        Some("ALTER TABLE agents ADD COLUMN emoji BLOB"),
        Some("ALTER TABLE agents ADD COLUMN emoji TEXT NOT NULL DEFAULT ''"),
        Some("ALTER TABLE agents ADD COLUMN emoji TEXT DEFAULT 'unexpected'"),
        Some("ALTER TABLE agents ADD COLUMN emoji TEXT GENERATED ALWAYS AS (name) VIRTUAL"),
    ] {
        let pool = old_database().await;
        if let Some(sql) = altered_column {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        register_47(&pool, retired_47().checksum.as_ref()).await;
        let before = snapshot(&pool).await;

        let error = run(&pool, &current_migrator()).await.unwrap_err();

        assert_validation_prefix(error, HISTORY_MISMATCH_PREFIX);
        assert_eq!(snapshot(&pool).await, before, "shape: {altered_column:?}");
    }
}

#[tokio::test]
async fn accepting_47_does_not_hide_a_later_unknown_anomaly_or_change_any_data() {
    let pool = historical_47_database().await;
    // This anomaly is encountered after 47 has passed both compatibility checks.
    sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = 56")
        .execute(&pool)
        .await
        .unwrap();
    let before = snapshot(&pool).await;

    let error = run(&pool, &current_migrator()).await.unwrap_err();

    assert_validation_prefix(error, HISTORY_MISMATCH_PREFIX);
    assert_eq!(snapshot(&pool).await, before);
    assert!(!has_column(&pool, "config_dir").await);
}

#[tokio::test]
async fn a_failed_later_migration_rolls_back_earlier_pending_schema_data_and_records() {
    let pool = empty_pool().await;
    sqlx::raw_sql(
        "CREATE TABLE preserved_data (id INTEGER PRIMARY KEY, value TEXT NOT NULL);
         INSERT INTO preserved_data VALUES (1, 'original');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = snapshot(&pool).await;
    let migration = |version, sql| {
        Migration::new(
            version,
            Cow::Borrowed("rollback fixture"),
            MigrationType::Simple,
            Cow::Borrowed(sql),
            false,
        )
    };
    let migrator = Migrator {
        migrations: Cow::Owned(vec![
            migration(
                1,
                "UPDATE preserved_data SET value = 'partially migrated';
                 CREATE TABLE should_be_rolled_back (id INTEGER);
                 INSERT INTO should_be_rolled_back VALUES (1);",
            ),
            migration(
                2,
                "INSERT INTO nonexistent_later_migration_table VALUES (1);",
            ),
        ]),
        ..Migrator::DEFAULT
    };

    let error = run(&pool, &migrator).await.unwrap_err();

    assert!(matches!(
        error,
        AppError::Migrate(MigrateError::ExecuteMigration(_, 2))
    ));
    assert_eq!(snapshot(&pool).await, before);
}
