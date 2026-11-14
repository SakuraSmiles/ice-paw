use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::TimeZone;
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;
use tokio::sync::Barrier;

use super::update;
use crate::db::models::ScheduledTaskUpdate;
use crate::db::repo::task;
use crate::error::AppError;

const TASK_ID: &str = "editing-task";
const ORIGINAL_NEXT: &str = "2099-02-01 10:11:12";
const PAST_ONCE: &str = r#"{"at":"2000-01-01 12:00:00"}"#;
const FUTURE_ONCE: &str = r#"{"at":"2099-06-01 12:00:00"}"#;

async fn initialize(pool: &SqlitePool) {
    sqlx::migrate!("./src/db/migrations")
        .run(pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO agents (id, name, provider, model, api_key_ref)
         VALUES ('editing-agent', 'Original Agent', 'mock', 'fixture', 'fixture-slot'),
                ('other-agent', 'Other Agent', 'mock', 'fixture', 'other-fixture-slot');
         INSERT INTO conversations (id, agent_id, title)
         VALUES ('carrier', 'editing-agent', 'Existing carrier'),
                ('destination-a', 'editing-agent', 'Destination A'),
                ('destination-b', 'editing-agent', 'Destination B');
         INSERT INTO scheduled_tasks
           (id, name, agent_id, schedule_kind, schedule_data, prompt, target_conv_id,
            miss_policy, deliver_to_conv_id, preauth, enabled, next_run, last_run_at,
            created_at, updated_at)
         VALUES ('editing-task', 'Original name', 'editing-agent', 'daily', '{\"time\":\"09:00\"}',
                 'Original prompt', 'carrier', 'run_once', 'destination-a', 'none', 1,
                 '2099-02-01 10:11:12', '2000-01-01 01:02:03',
                 '1999-01-01 01:02:03', '2000-01-02 01:02:03');
         INSERT INTO task_runs
           (id, task_id, conv_id, status, summary, error, started_at, finished_at)
         VALUES ('old-run', 'editing-task', 'carrier', 'done', 'Keep this result', NULL,
                 '2000-01-01 01:02:03', '2000-01-01 01:03:04');",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(":memory:")
                .foreign_keys(true),
        )
        .await
        .unwrap();
    initialize(&pool).await;
    pool
}

fn patch() -> ScheduledTaskUpdate {
    ScheduledTaskUpdate {
        id: TASK_ID.into(),
        name: None,
        agent_id: None,
        schedule_kind: None,
        schedule_data: None,
        prompt: None,
        miss_policy: None,
        deliver_to_conv_id: None,
        preauth: None,
        enabled: None,
    }
}

#[derive(Debug, PartialEq)]
struct State {
    task: Option<Value>,
    history: Value,
    conversations: Vec<(String, String, String)>,
}

async fn state(pool: &SqlitePool) -> State {
    State {
        task: task::get_by_id(pool, TASK_ID)
            .await
            .unwrap()
            .map(|row| serde_json::to_value(row).unwrap()),
        history: serde_json::to_value(task::list_runs(pool, TASK_ID, 100).await.unwrap()).unwrap(),
        conversations: sqlx::query_as("SELECT id, agent_id, title FROM conversations ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap(),
    }
}

async fn assert_rejected_without_changes(pool: &SqlitePool, input: &ScheduledTaskUpdate) {
    let before = state(pool).await;
    assert!(update(pool, input).await.is_err());
    assert_eq!(state(pool).await, before);
}

fn valid_schedule_patch() -> ScheduledTaskUpdate {
    ScheduledTaskUpdate {
        name: Some("New name".into()),
        prompt: Some("New prompt".into()),
        schedule_kind: Some("once".into()),
        schedule_data: Some(FUTURE_ONCE.into()),
        preauth: Some("commands".into()),
        ..patch()
    }
}

#[tokio::test]
async fn replacing_an_enabled_daily_task_with_a_past_once_task_does_not_partially_save() {
    let pool = pool().await;
    let input = ScheduledTaskUpdate {
        schedule_data: Some(PAST_ONCE.into()),
        ..valid_schedule_patch()
    };

    assert_rejected_without_changes(&pool, &input).await;
}

#[tokio::test]
async fn enabling_an_expired_once_task_keeps_it_disabled_when_validation_fails() {
    let pool = pool().await;
    sqlx::query(
        "UPDATE scheduled_tasks SET schedule_kind = 'once', schedule_data = ?,
         enabled = 0, next_run = NULL WHERE id = ?",
    )
    .bind(PAST_ONCE)
    .bind(TASK_ID)
    .execute(&pool)
    .await
    .unwrap();
    let input = ScheduledTaskUpdate {
        name: Some("Do not save this name".into()),
        enabled: Some(1),
        ..patch()
    };

    assert_rejected_without_changes(&pool, &input).await;

    let stored = task::get_by_id(&pool, TASK_ID).await.unwrap().unwrap();
    assert_eq!(stored.enabled, 0);
    assert_eq!(stored.next_run, None);
}

#[tokio::test]
async fn an_invalid_cron_expression_does_not_save_any_other_fields() {
    let pool = pool().await;
    let input = ScheduledTaskUpdate {
        schedule_kind: Some("cron".into()),
        schedule_data: Some(r#"{"expr":"not a cron expression"}"#.into()),
        ..valid_schedule_patch()
    };

    assert_rejected_without_changes(&pool, &input).await;
}

#[tokio::test]
async fn a_valid_update_saves_fields_and_schedule_together_without_changing_execution_history() {
    let pool = pool().await;
    let before = state(&pool).await;
    let input = ScheduledTaskUpdate {
        agent_id: Some("other-agent".into()),
        miss_policy: Some("skip".into()),
        deliver_to_conv_id: Some(Some("destination-b".into())),
        enabled: Some(1),
        ..valid_schedule_patch()
    };

    let saved = update(&pool, &input).await.unwrap();

    assert_eq!(saved.name, "New name");
    assert_eq!(saved.prompt, "New prompt");
    assert_eq!(saved.agent_id, "other-agent");
    assert_eq!(saved.schedule_kind, "once");
    assert_eq!(saved.schedule_data, FUTURE_ONCE);
    assert_eq!(saved.preauth, "commands");
    assert_eq!(saved.miss_policy, "skip");
    assert_eq!(saved.deliver_to_conv_id.as_deref(), Some("destination-b"));
    let expected_next = chrono::Local
        .with_ymd_and_hms(2099, 6, 1, 12, 0, 0)
        .single()
        .unwrap()
        .with_timezone(&chrono::Utc)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    assert_eq!(saved.next_run.as_deref(), Some(expected_next.as_str()));
    assert_eq!(saved.last_run_at.as_deref(), Some("2000-01-01 01:02:03"));
    assert_eq!(saved.target_conv_id.as_deref(), Some("carrier"));
    assert_eq!(saved.created_at, "1999-01-01 01:02:03");
    let after = state(&pool).await;
    assert_eq!(after.task, Some(serde_json::to_value(saved).unwrap()));
    assert_eq!(after.history, before.history);
    assert_eq!(after.conversations, before.conversations);
}

#[tokio::test]
async fn changing_only_name_and_prompt_preserves_the_next_run_time() {
    let pool = pool().await;
    let input = ScheduledTaskUpdate {
        name: Some("Renamed".into()),
        prompt: Some("Reworded".into()),
        ..patch()
    };

    let saved = update(&pool, &input).await.unwrap();

    assert_eq!(saved.name, "Renamed");
    assert_eq!(saved.prompt, "Reworded");
    assert_eq!(saved.next_run.as_deref(), Some(ORIGINAL_NEXT));
    assert_eq!(saved.last_run_at.as_deref(), Some("2000-01-01 01:02:03"));
}

#[tokio::test]
async fn submitting_unchanged_schedule_fields_from_the_full_form_does_not_reschedule() {
    let pool = pool().await;
    let input = ScheduledTaskUpdate {
        name: Some("Renamed in full form".into()),
        prompt: Some("Full form prompt".into()),
        schedule_kind: Some("daily".into()),
        schedule_data: Some(r#"{"time":"09:00"}"#.into()),
        enabled: Some(1),
        ..patch()
    };

    let saved = update(&pool, &input).await.unwrap();

    assert_eq!(saved.next_run.as_deref(), Some(ORIGINAL_NEXT));
    assert_eq!(saved.last_run_at.as_deref(), Some("2000-01-01 01:02:03"));
}

#[tokio::test]
async fn changing_a_disabled_tasks_plan_keeps_next_run_empty() {
    let pool = pool().await;
    sqlx::query("UPDATE scheduled_tasks SET enabled = 0, next_run = NULL WHERE id = ?")
        .bind(TASK_ID)
        .execute(&pool)
        .await
        .unwrap();

    let saved = update(&pool, &valid_schedule_patch()).await.unwrap();

    assert_eq!(saved.schedule_kind, "once");
    assert_eq!(saved.schedule_data, FUTURE_ONCE);
    assert_eq!(saved.enabled, 0);
    assert_eq!(saved.next_run, None);
    assert_eq!(saved.last_run_at.as_deref(), Some("2000-01-01 01:02:03"));
}

#[tokio::test]
async fn updating_a_missing_task_does_not_create_or_modify_other_data() {
    let pool = pool().await;
    let input = ScheduledTaskUpdate {
        id: "missing-task".into(),
        ..valid_schedule_patch()
    };
    let before = state(&pool).await;

    let error = update(&pool, &input).await.unwrap_err();

    assert!(matches!(error, AppError::NotFound { .. }));
    assert_eq!(state(&pool).await, before);
    assert_eq!(task::list(&pool).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_missing_delivery_destination_does_not_save_other_edits() {
    let pool = pool().await;
    let input = ScheduledTaskUpdate {
        deliver_to_conv_id: Some(Some("missing-destination".into())),
        ..valid_schedule_patch()
    };

    assert_rejected_without_changes(&pool, &input).await;
}

#[tokio::test]
async fn a_database_write_error_rolls_back_the_entire_edit() {
    let pool = pool().await;
    sqlx::query(
        "CREATE TRIGGER reject_edit BEFORE UPDATE ON scheduled_tasks
         BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();

    assert_rejected_without_changes(&pool, &valid_schedule_patch()).await;
}

#[tokio::test]
async fn failure_to_decode_the_saved_row_rolls_back_before_returning() {
    let pool = pool().await;
    sqlx::query(
        "CREATE TRIGGER break_readback AFTER UPDATE ON scheduled_tasks
         WHEN typeof(NEW.name) != 'blob'
         BEGIN UPDATE scheduled_tasks SET name = X'80FF' WHERE id = NEW.id; END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = state(&pool).await;

    let error = update(&pool, &valid_schedule_patch()).await.unwrap_err();

    assert!(matches!(
        error,
        AppError::Database(sqlx::Error::ColumnDecode { .. })
    ));
    assert_eq!(state(&pool).await, before);
}

#[tokio::test]
async fn disappearance_during_save_rolls_back_the_task_and_its_history() {
    let pool = pool().await;
    sqlx::query(
        "CREATE TRIGGER delete_during_save AFTER UPDATE ON scheduled_tasks
         BEGIN
           DELETE FROM task_runs WHERE task_id = NEW.id;
           DELETE FROM scheduled_tasks WHERE id = NEW.id;
         END",
    )
    .execute(&pool)
    .await
    .unwrap();

    assert_rejected_without_changes(&pool, &valid_schedule_patch()).await;
}

#[tokio::test]
async fn an_ignored_zero_row_update_is_an_error_even_when_the_old_row_still_exists() {
    let pool = pool().await;
    sqlx::query(
        "CREATE TRIGGER ignore_edit BEFORE UPDATE ON scheduled_tasks
         BEGIN SELECT RAISE(IGNORE); END",
    )
    .execute(&pool)
    .await
    .unwrap();

    assert_rejected_without_changes(&pool, &valid_schedule_patch()).await;
}

#[tokio::test]
async fn json_delivery_target_omission_null_and_value_mean_keep_clear_and_set() {
    let pool = pool().await;
    let omitted: ScheduledTaskUpdate =
        serde_json::from_value(json!({ "id": TASK_ID, "name": "Keep destination" })).unwrap();
    assert_eq!(omitted.deliver_to_conv_id, None);
    let kept = update(&pool, &omitted).await.unwrap();
    assert_eq!(kept.deliver_to_conv_id.as_deref(), Some("destination-a"));

    let cleared: ScheduledTaskUpdate =
        serde_json::from_value(json!({ "id": TASK_ID, "deliver_to_conv_id": null })).unwrap();
    assert_eq!(cleared.deliver_to_conv_id, Some(None));
    assert_eq!(
        update(&pool, &cleared).await.unwrap().deliver_to_conv_id,
        None
    );

    let selected: ScheduledTaskUpdate = serde_json::from_value(json!({
        "id": TASK_ID,
        "deliver_to_conv_id": "destination-b"
    }))
    .unwrap();
    assert_eq!(
        selected.deliver_to_conv_id,
        Some(Some("destination-b".into()))
    );
    let saved = update(&pool, &selected).await.unwrap();
    assert_eq!(saved.deliver_to_conv_id.as_deref(), Some("destination-b"));
    assert_eq!(saved.next_run.as_deref(), Some(ORIGINAL_NEXT));
}

async fn file_pool() -> (SqlitePool, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "ice-paw-task-editing-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .min_connections(2)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .foreign_keys(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(Duration::from_secs(5)),
        )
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
        .starts_with("ice-paw-task-editing-"));
    // Only these fixture-owned files are removed; never recurse into a directory.
    for suffix in ["", "-wal", "-shm"] {
        let mut file = path.as_os_str().to_owned();
        file.push(suffix);
        let file = PathBuf::from(file);
        // Windows may briefly retain a closing SQLite handle after pool.close.
        // Retry only sharing violations, never permission or assertion failures.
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_partial_edits_preserve_both_callers_changes() {
    let (pool, path) = file_pool().await;
    let before = state(&pool).await;
    let barrier = Arc::new(Barrier::new(3));
    let launch = |input: ScheduledTaskUpdate| {
        let pool = pool.clone();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            update(&pool, &input).await
        })
    };
    let rename = launch(ScheduledTaskUpdate {
        name: Some("Concurrent name".into()),
        ..patch()
    });
    let reprompt = launch(ScheduledTaskUpdate {
        prompt: Some("Concurrent prompt".into()),
        ..patch()
    });
    barrier.wait().await;
    let (rename, reprompt) = tokio::join!(rename, reprompt);
    rename.unwrap().unwrap();
    reprompt.unwrap().unwrap();

    let saved = task::get_by_id(&pool, TASK_ID).await.unwrap().unwrap();
    assert_eq!(saved.name, "Concurrent name");
    assert_eq!(saved.prompt, "Concurrent prompt");
    assert_eq!(saved.next_run.as_deref(), Some(ORIGINAL_NEXT));
    assert_eq!(saved.last_run_at.as_deref(), Some("2000-01-01 01:02:03"));
    let after = state(&pool).await;
    assert_eq!(after.history, before.history);
    assert_eq!(after.conversations, before.conversations);
    close_file_pool(pool, &path).await;
}
