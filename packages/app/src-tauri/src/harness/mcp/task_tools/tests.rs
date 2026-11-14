use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use super::*;
use crate::db::models::ScheduledTaskRow;

const TASK_ID: &str = "editable-task";
const FUTURE: &str = "2999-01-01 08:00:00";
const LAST_RUN: &str = "2026-01-01 08:00:00";

async fn context() -> ToolContext {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(":memory:")
                .foreign_keys(true),
        )
        .await
        .unwrap();
    sqlx::migrate!("./src/db/migrations")
        .run(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO agents (id, name, provider, model, api_key_ref) VALUES ('task-agent', 'Task test', 'anthropic', 'test', '')")
        .execute(&pool).await.unwrap();
    for (id, title) in [
        ("caller", "Calling conversation"),
        ("carrier", "Task carrier"),
        ("destination", "Destination title"),
    ] {
        sqlx::query("INSERT INTO conversations (id, agent_id, title, kind) VALUES (?, 'task-agent', ?, 'chat')")
            .bind(id).bind(title).execute(&pool).await.unwrap();
    }
    task::create(
        &pool,
        TASK_ID,
        &NewScheduledTask {
            name: "Original task".into(),
            agent_id: "task-agent".into(),
            schedule_kind: "interval".into(),
            schedule_data: r#"{"minutes":30}"#.into(),
            prompt: "Original prompt".into(),
            miss_policy: Some("run_once".into()),
            deliver_to_conv_id: Some("destination".into()),
            preauth: Some("commands".into()),
            enabled: Some(1),
        },
        Some(FUTURE),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE scheduled_tasks SET target_conv_id = 'carrier', last_run_at = ?, updated_at = '2026-01-02 08:00:00' WHERE id = ?")
        .bind(LAST_RUN).bind(TASK_ID).execute(&pool).await.unwrap();
    task::insert_run(&pool, "historical-run", TASK_ID, "carrier")
        .await
        .unwrap();
    task::finish_run(
        &pool,
        "historical-run",
        "done",
        Some("Previous result"),
        None,
    )
    .await
    .unwrap();
    ToolContext {
        conv_id: "caller".into(),
        agent_id: "task-agent".into(),
        project_id: None,
        workspace: None,
        pool,
        api_key: None,
        app_handle: None,
        proposal_registry: None,
        turn_id: None,
        cancel: None,
        tool_use_id: None,
    }
}

async fn row(ctx: &ToolContext) -> ScheduledTaskRow {
    task::get_by_id(&ctx.pool, TASK_ID).await.unwrap().unwrap()
}

async fn snapshot(ctx: &ToolContext) -> Value {
    let conversations: Vec<(String, String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT id, agent_id, title, project_id, kind FROM conversations ORDER BY id",
    )
    .fetch_all(&ctx.pool)
    .await
    .unwrap();
    json!({
        "task": row(ctx).await,
        "runs": task::list_runs(&ctx.pool, TASK_ID, 20).await.unwrap(),
        "conversations": conversations,
    })
}

async fn update(ctx: &ToolContext, args: Value) -> AppResult<Value> {
    let result = UpdateScheduledTaskTool
        .execute_with_context(&args.to_string(), ctx)
        .await?;
    Ok(serde_json::from_str(&result).unwrap())
}

fn assert_plan_and_authority_unchanged(before: &ScheduledTaskRow, after: &ScheduledTaskRow) {
    assert_eq!(after.schedule_kind, before.schedule_kind);
    assert_eq!(after.schedule_data, before.schedule_data);
    assert_eq!(after.next_run, before.next_run);
    assert_eq!(after.last_run_at, before.last_run_at);
    assert_eq!(after.target_conv_id, before.target_conv_id);
    assert_eq!(after.preauth, before.preauth);
    assert_eq!(after.enabled, before.enabled);
}

#[tokio::test]
async fn prompt_only_updates_by_id_or_name_preserve_the_plan_and_execution_history() {
    for target in [TASK_ID, "Original task"] {
        let ctx = context().await;
        let before = row(&ctx).await;
        let history = task::list_runs(&ctx.pool, TASK_ID, 20).await.unwrap();
        let result = update(&ctx, json!({"task": target, "prompt": "Revised prompt"}))
            .await
            .unwrap();
        let after = row(&ctx).await;
        assert_eq!(after.prompt, "Revised prompt");
        assert_eq!(after.name, before.name);
        assert_eq!(after.deliver_to_conv_id, before.deliver_to_conv_id);
        assert_plan_and_authority_unchanged(&before, &after);
        assert_eq!(result["updated"], true);
        assert_eq!(result["id"], TASK_ID);
        assert_eq!(result["next_run"], FUTURE);
        assert_eq!(
            serde_json::to_value(task::list_runs(&ctx.pool, TASK_ID, 20).await.unwrap()).unwrap(),
            serde_json::to_value(history).unwrap()
        );
    }
}

#[tokio::test]
async fn an_explicit_schedule_update_replans_without_fabricating_an_execution() {
    let ctx = context().await;
    let result = update(
        &ctx,
        json!({"task": TASK_ID, "interval_minutes": 45, "prompt": "New plan"}),
    )
    .await
    .unwrap();
    let after = row(&ctx).await;
    assert_eq!(after.schedule_kind, "interval");
    assert_eq!(
        serde_json::from_str::<Value>(&after.schedule_data).unwrap(),
        json!({"minutes":45})
    );
    assert!(after.next_run.is_some());
    assert_ne!(after.next_run.as_deref(), Some(FUTURE));
    assert_eq!(result["next_run"], json!(after.next_run));
    assert_eq!(after.last_run_at.as_deref(), Some(LAST_RUN));
    assert_eq!(after.preauth, "commands");
    assert_eq!(after.enabled, 1);
    assert_eq!(after.target_conv_id.as_deref(), Some("carrier"));
    assert_eq!(
        task::list_runs(&ctx.pool, TASK_ID, 20).await.unwrap().len(),
        1
    );
}

#[tokio::test]
async fn invalid_cron_does_not_partially_save_other_fields() {
    let ctx = context().await;
    let before = snapshot(&ctx).await;
    let error = update(
        &ctx,
        json!({
            "task": TASK_ID,
            "name": "Must not persist",
            "prompt": "Must not run",
            "cron": "not a valid cron expression",
            "deliver_to": "",
            "miss_policy": "skip"
        }),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("cron"));
    assert_eq!(snapshot(&ctx).await, before);
}

#[tokio::test]
async fn database_write_failure_is_returned_without_partial_changes() {
    let ctx = context().await;
    let before = snapshot(&ctx).await;
    sqlx::query("CREATE TRIGGER reject_task_edit BEFORE UPDATE ON scheduled_tasks BEGIN SELECT RAISE(FAIL, 'injected task write failure'); END")
        .execute(&ctx.pool).await.unwrap();
    let error = update(
        &ctx,
        json!({"task": TASK_ID, "prompt": "Rejected edit", "interval_minutes": 45}),
    )
    .await
    .unwrap_err();
    assert!(matches!(&error, AppError::Database(_)), "{error}");
    assert!(error.to_string().contains("injected task write failure"));
    assert_eq!(snapshot(&ctx).await, before);
}

#[tokio::test]
async fn database_readback_failure_is_returned_and_the_edit_is_rolled_back() {
    let ctx = context().await;
    let before = snapshot(&ctx).await;
    // SQLite accepts nonnumeric TEXT in an INTEGER-affinity column, but the
    // ScheduledTaskRow decoder rejects it. The write succeeds; readback fails.
    sqlx::query("CREATE TRIGGER poison_task_readback AFTER UPDATE OF prompt ON scheduled_tasks BEGIN UPDATE scheduled_tasks SET enabled = 'unreadable' WHERE id = NEW.id; END")
        .execute(&ctx.pool).await.unwrap();
    let error = update(&ctx, json!({"task": TASK_ID, "prompt": "Must roll back"}))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, AppError::Database(sqlx::Error::ColumnDecode { .. })),
        "expected the post-write row decoder to fail: {error}"
    );
    assert_eq!(snapshot(&ctx).await, before);
    sqlx::query("DROP TRIGGER poison_task_readback")
        .execute(&ctx.pool)
        .await
        .unwrap();
    update(&ctx, json!({"task": TASK_ID, "prompt": "Retry succeeds"}))
        .await
        .unwrap();
    assert_eq!(row(&ctx).await.prompt, "Retry succeeds");
}

#[tokio::test]
async fn editing_disabled_tasks_keeps_them_disabled_and_without_a_next_run() {
    for expired_once in [false, true] {
        let ctx = context().await;
        sqlx::query("UPDATE scheduled_tasks SET enabled = 0, next_run = NULL WHERE id = ?")
            .bind(TASK_ID)
            .execute(&ctx.pool)
            .await
            .unwrap();
        if expired_once {
            sqlx::query("UPDATE scheduled_tasks SET schedule_kind = 'once', schedule_data = '{\"at\":\"2000-01-01 08:00:00\"}' WHERE id = ?")
                .bind(TASK_ID).execute(&ctx.pool).await.unwrap();
        }
        let before = row(&ctx).await;
        let args = if expired_once {
            json!({"task": TASK_ID, "prompt": "Revised completed task"})
        } else {
            json!({"task": TASK_ID, "prompt": "Revised paused task", "interval_minutes": 45})
        };
        let result = update(&ctx, args).await.unwrap();
        let after = row(&ctx).await;
        assert_eq!(after.enabled, 0);
        assert!(after.next_run.is_none());
        assert!(result["next_run"].is_null());
        assert_eq!(after.last_run_at, before.last_run_at);
        assert_eq!(after.preauth, before.preauth);
        assert_eq!(after.target_conv_id, before.target_conv_id);
        if expired_once {
            assert_plan_and_authority_unchanged(&before, &after);
        } else {
            assert_eq!(
                serde_json::from_str::<Value>(&after.schedule_data).unwrap(),
                json!({"minutes":45})
            );
        }
    }
}

#[tokio::test]
async fn forwarding_omission_preserves_empty_string_clears_and_title_sets_target() {
    let ctx = context().await;
    let before = row(&ctx).await;
    update(&ctx, json!({"task": TASK_ID, "name": "Renamed task"}))
        .await
        .unwrap();
    assert_eq!(
        row(&ctx).await.deliver_to_conv_id,
        before.deliver_to_conv_id
    );

    update(&ctx, json!({"task": TASK_ID, "deliver_to": ""}))
        .await
        .unwrap();
    let cleared = row(&ctx).await;
    assert!(cleared.deliver_to_conv_id.is_none());
    assert_plan_and_authority_unchanged(&before, &cleared);

    update(
        &ctx,
        json!({"task": TASK_ID, "deliver_to": "Destination title"}),
    )
    .await
    .unwrap();
    let restored = row(&ctx).await;
    assert_eq!(restored.deliver_to_conv_id.as_deref(), Some("destination"));
    assert_plan_and_authority_unchanged(&before, &restored);
}

#[tokio::test]
async fn task_lookup_database_errors_are_returned_as_database_errors() {
    let ctx = context().await;
    let before = snapshot(&ctx).await;
    sqlx::query("ALTER TABLE scheduled_tasks RENAME TO unavailable_tasks")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let error = update(&ctx, json!({"task": TASK_ID, "prompt": "Must not save"}))
        .await
        .unwrap_err();
    assert!(matches!(&error, AppError::Database(_)), "{error}");
    sqlx::query("ALTER TABLE unavailable_tasks RENAME TO scheduled_tasks")
        .execute(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(snapshot(&ctx).await, before);
}

#[tokio::test]
async fn forwarding_lookup_database_errors_do_not_become_missing_target_messages() {
    let ctx = context().await;
    let before = snapshot(&ctx).await;
    sqlx::query("ALTER TABLE conversations RENAME COLUMN title TO unavailable_title")
        .execute(&ctx.pool)
        .await
        .unwrap();
    let error = update(
        &ctx,
        json!({"task": TASK_ID, "deliver_to": "destination", "prompt": "Must not save"}),
    )
    .await
    .unwrap_err();
    assert!(matches!(&error, AppError::Database(_)), "{error}");
    sqlx::query("ALTER TABLE conversations RENAME COLUMN unavailable_title TO title")
        .execute(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(snapshot(&ctx).await, before);
}
