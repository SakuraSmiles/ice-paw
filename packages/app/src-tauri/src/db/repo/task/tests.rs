use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use tokio::sync::Barrier;

use super::*;

async fn initialize(pool: &SqlitePool) {
    sqlx::migrate!("./src/db/migrations")
        .run(pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO agents (id, name, provider, model, api_key_ref)
         VALUES ('agent-a', 'Agent A', 'mock', 'fixture', 'fixture-a'),
                ('agent-b', 'Agent B', 'mock', 'fixture', 'fixture-b');
         INSERT INTO projects (id, name) VALUES ('project-a', 'Project A'), ('project-b', 'Project B');",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn memory_pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    initialize(&pool).await;
    pool
}

/// A real file database exercises SQLite's write-lock waiting across multiple
/// connections. Shared-cache memory databases use SQLITE_LOCKED instead and
/// cannot represent the production BEGIN IMMEDIATE serialization contract.
async fn concurrent_pool() -> (SqlitePool, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "ice-paw-task-carrier-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .min_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    initialize(&pool).await;
    (pool, path)
}

async fn close_file_pool(pool: SqlitePool, path: &Path) {
    pool.close().await;
    drop(pool);
    assert!(path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .starts_with("ice-paw-task-carrier-"));
    // Delete only the three exact files created by this fixture, never recurse.
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let file = PathBuf::from(name);
        // The pool is already closed. Windows can still briefly report a
        // sharing violation while a file handle is being released. Bound that
        // cleanup-only retry to 5 seconds; permission and other errors remain
        // immediate failures, and persistent sharing violations still fail.
        for attempt in 0..=100 {
            match std::fs::remove_file(&file) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error)
                    if cfg!(windows) && error.raw_os_error() == Some(32) && attempt < 100 =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => panic!("remove isolated SQLite fixture {}: {error}", file.display()),
            }
        }
    }
}

async fn new_task(pool: &SqlitePool, destination: Option<&str>) -> ScheduledTaskRow {
    create(
        pool,
        "task-a",
        &NewScheduledTask {
            name: "Accepted task name".into(),
            agent_id: "agent-a".into(),
            schedule_kind: "daily".into(),
            schedule_data: r#"{"time":"09:00"}"#.into(),
            prompt: "fixture task".into(),
            miss_policy: None,
            deliver_to_conv_id: destination.map(str::to_owned),
            preauth: None,
            enabled: None,
        },
        Some("2026-11-13 01:00:00"),
    )
    .await
    .unwrap()
}

async fn new_conversation(pool: &SqlitePool, id: &str, project: Option<&str>) -> ConversationRow {
    conversation::create(
        pool,
        id,
        &NewConversation {
            agent_id: "agent-a".into(),
            title: Some(id.into()),
            project_id: project.map(str::to_owned),
            kind: None,
            initiator_agent_id: None,
            parent_conversation_id: None,
            auto_approve: None,
        },
    )
    .await
    .unwrap()
}

async fn conversation_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM conversations")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn task_state(pool: &SqlitePool) -> Option<serde_json::Value> {
    get_by_id(pool, "task-a")
        .await
        .unwrap()
        .map(|task| serde_json::to_value(task).unwrap())
}

async fn concurrent_ensure(
    pool: &SqlitePool,
    snapshot: &ScheduledTaskRow,
) -> (ConversationRow, ConversationRow) {
    let barrier = Arc::new(Barrier::new(3));
    let attempt = |snapshot: ScheduledTaskRow| {
        let pool = pool.clone();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            ensure_target_conversation(&pool, &snapshot).await
        })
    };
    // Both callers retain their independently captured old binding after the
    // barrier; a later caller must not trust that stale value even if it waits.
    let first = attempt(snapshot.clone());
    let second = attempt(snapshot.clone());
    barrier.wait().await;
    let (first, second) = tokio::join!(first, second);
    (first.unwrap().unwrap(), second.unwrap().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_first_runs_with_null_snapshots_share_one_carrier() {
    let (pool, path) = concurrent_pool().await;
    let snapshot = new_task(&pool, None).await;
    assert!(snapshot.target_conv_id.is_none());

    let (first, second) = concurrent_ensure(&pool, &snapshot).await;

    assert_eq!(first.id, second.id);
    assert_eq!(conversation_count(&pool).await, 1);
    assert_eq!(
        get_by_id(&pool, &snapshot.id)
            .await
            .unwrap()
            .unwrap()
            .target_conv_id,
        Some(first.id)
    );
    close_file_pool(pool, &path).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_rebuilds_after_carrier_deletion_share_one_replacement() {
    let (pool, path) = concurrent_pool().await;
    let task = new_task(&pool, None).await;
    let old = ensure_target_conversation(&pool, &task).await.unwrap();
    let snapshot = get_by_id(&pool, &task.id).await.unwrap().unwrap();
    assert_eq!(snapshot.target_conv_id.as_deref(), Some(old.id.as_str()));
    conversation::delete(&pool, &old.id).await.unwrap();

    let (first, second) = concurrent_ensure(&pool, &snapshot).await;

    assert_eq!(first.id, second.id);
    assert_ne!(first.id, old.id);
    assert_eq!(conversation_count(&pool).await, 1);
    assert_eq!(
        get_by_id(&pool, &task.id)
            .await
            .unwrap()
            .unwrap()
            .target_conv_id,
        Some(first.id)
    );
    close_file_pool(pool, &path).await;
}

#[tokio::test]
async fn a_stale_nonnull_snapshot_cannot_replace_the_current_binding() {
    let pool = memory_pool().await;
    let mut snapshot = new_task(&pool, None).await;
    let current = ensure_target_conversation(&pool, &snapshot).await.unwrap();
    let unrelated = new_conversation(&pool, "unrelated", None).await;
    snapshot.target_conv_id = Some(unrelated.id);
    let before = task_state(&pool).await;

    let reused = ensure_target_conversation(&pool, &snapshot).await.unwrap();

    assert_eq!(reused.id, current.id);
    assert_eq!(conversation_count(&pool).await, 2);
    assert_eq!(task_state(&pool).await, before);
}

#[tokio::test]
async fn creating_a_carrier_uses_the_accepted_configuration_snapshot() {
    let pool = memory_pool().await;
    new_conversation(&pool, "destination-a", Some("project-a")).await;
    new_conversation(&pool, "destination-b", Some("project-b")).await;
    let snapshot = new_task(&pool, Some("destination-a")).await;
    sqlx::query(
        "UPDATE scheduled_tasks SET agent_id = 'agent-b', name = 'Future task name',
         deliver_to_conv_id = 'destination-b' WHERE id = 'task-a'",
    )
    .execute(&pool)
    .await
    .unwrap();

    let created = ensure_target_conversation(&pool, &snapshot).await.unwrap();

    assert_eq!(created.agent_id, "agent-a");
    assert_eq!(created.title, snapshot.name);
    assert_eq!(created.project_id.as_deref(), Some("project-a"));
    assert_eq!(created.kind, "chat");
    assert_eq!(created.auto_approve, 0);
    let latest = get_by_id(&pool, &snapshot.id).await.unwrap().unwrap();
    assert_eq!(latest.agent_id, "agent-b");
    assert_eq!(latest.name, "Future task name");
    assert_eq!(latest.deliver_to_conv_id.as_deref(), Some("destination-b"));
}

#[tokio::test]
async fn a_deleted_delivery_destination_allows_a_carrier_outside_any_project() {
    let pool = memory_pool().await;
    let snapshot = new_task(&pool, Some("deleted-destination")).await;

    let created = ensure_target_conversation(&pool, &snapshot).await.unwrap();

    assert_eq!(created.project_id, None);
    assert_eq!(conversation_count(&pool).await, 1);
}

#[tokio::test]
async fn failed_or_ignored_binding_updates_roll_back_the_new_conversation() {
    for action in ["RAISE(ABORT, 'fixture binding failure')", "RAISE(IGNORE)"] {
        let pool = memory_pool().await;
        let snapshot = new_task(&pool, None).await;
        let trigger = format!(
            "CREATE TRIGGER reject_binding BEFORE UPDATE OF target_conv_id ON scheduled_tasks
             BEGIN SELECT {action}; END"
        );
        sqlx::query(&trigger).execute(&pool).await.unwrap();
        let before = task_state(&pool).await;

        let result = ensure_target_conversation(&pool, &snapshot).await;

        assert!(result.is_err(), "binding rejection must fail: {action}");
        assert_eq!(conversation_count(&pool).await, 0);
        assert_eq!(task_state(&pool).await, before);
    }
}

#[tokio::test]
async fn a_deleted_task_cannot_leave_a_new_conversation_behind() {
    let pool = memory_pool().await;
    let snapshot = new_task(&pool, None).await;
    delete(&pool, &snapshot.id).await.unwrap();

    let error = ensure_target_conversation(&pool, &snapshot)
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        AppError::NotFound {
            resource: "scheduled_task",
            ..
        }
    ));
    assert_eq!(conversation_count(&pool).await, 0);
    assert!(task_state(&pool).await.is_none());
}

#[tokio::test]
async fn database_errors_reading_carriers_or_destinations_are_not_treated_as_missing() {
    for is_carrier in [false, true] {
        let pool = memory_pool().await;
        new_conversation(&pool, "unreadable", Some("project-a")).await;
        let snapshot = new_task(&pool, Some("unreadable")).await;
        if is_carrier {
            sqlx::query(
                "UPDATE scheduled_tasks SET target_conv_id = 'unreadable' WHERE id = 'task-a'",
            )
            .execute(&pool)
            .await
            .unwrap();
        }
        // SQLite permits this storage type, but ConversationRow cannot decode
        // it. A mistakenly swallowed lookup error would create a valid second
        // row, so this distinguishes a real DB error from a missing target.
        sqlx::query("UPDATE conversations SET pinned = 'invalid-integer' WHERE id = 'unreadable'")
            .execute(&pool)
            .await
            .unwrap();
        let before = task_state(&pool).await;

        let error = ensure_target_conversation(&pool, &snapshot)
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            AppError::Database(sqlx::Error::ColumnDecode { .. })
        ));
        assert_eq!(conversation_count(&pool).await, 1);
        assert_eq!(task_state(&pool).await, before);
    }
}

#[tokio::test]
async fn conversation_creation_failure_keeps_the_task_unbound() {
    let pool = memory_pool().await;
    let snapshot = new_task(&pool, None).await;
    sqlx::query("DELETE FROM agents WHERE id = 'agent-a'")
        .execute(&pool)
        .await
        .unwrap();
    let before = task_state(&pool).await;

    let error = ensure_target_conversation(&pool, &snapshot)
        .await
        .unwrap_err();

    assert!(matches!(error, AppError::Database(_)));
    assert_eq!(conversation_count(&pool).await, 0);
    assert_eq!(task_state(&pool).await, before);
}

#[tokio::test]
async fn the_current_schedule_advances_once_and_rejects_the_same_old_snapshot() {
    let pool = memory_pool().await;
    let snapshot = new_task(&pool, None).await;

    assert!(
        schedule_next_if_current(&pool, &snapshot, Some("2026-11-14 01:00:00"), None)
            .await
            .unwrap()
    );

    let latest = get_by_id(&pool, &snapshot.id).await.unwrap().unwrap();
    assert_eq!(latest.next_run.as_deref(), Some("2026-11-14 01:00:00"));
    assert!(latest.last_run_at.is_some());
    let before = task_state(&pool).await;
    assert!(!schedule_next_if_current(&pool, &snapshot, None, Some(0))
        .await
        .unwrap());
    assert_eq!(task_state(&pool).await, before);
}

#[tokio::test]
async fn user_changed_disabled_or_deleted_schedules_are_not_overwritten() {
    for change in [
        "UPDATE scheduled_tasks SET next_run = '2026-12-01 08:00:00' WHERE id = 'task-a'",
        "UPDATE scheduled_tasks SET enabled = 0 WHERE id = 'task-a'",
        "DELETE FROM scheduled_tasks WHERE id = 'task-a'",
    ] {
        let pool = memory_pool().await;
        let snapshot = new_task(&pool, None).await;
        sqlx::query(change).execute(&pool).await.unwrap();
        let before = task_state(&pool).await;

        assert!(!schedule_next_if_current(&pool, &snapshot, None, Some(0))
            .await
            .unwrap());

        assert_eq!(task_state(&pool).await, before, "user change: {change}");
    }
}

#[tokio::test]
async fn conditional_schedule_updates_compare_null_and_can_disable_once_tasks() {
    let pool = memory_pool().await;
    let task = new_task(&pool, None).await;
    schedule_next(&pool, &task.id, None, None).await.unwrap();
    let snapshot = get_by_id(&pool, &task.id).await.unwrap().unwrap();
    assert!(snapshot.next_run.is_none());

    assert!(schedule_next_if_current(&pool, &snapshot, None, Some(0))
        .await
        .unwrap());

    let latest = get_by_id(&pool, &task.id).await.unwrap().unwrap();
    assert_eq!(latest.enabled, 0);
    assert!(latest.next_run.is_none());
}
