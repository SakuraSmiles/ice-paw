use std::future::Future;
use std::task::Poll;

use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::sync::oneshot;

use super::*;
use crate::db::models::NewScheduledTask;
use crate::db::repo::conversation;

const TASK_ID: &str = "guard-task";
const DUE: &str = "2000-01-01 00:00:00";
const LATER_DUE: &str = "2000-01-02 00:00:00";
const FUTURE: &str = "2999-01-01 00:00:00";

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
    sqlx::migrate!("./src/db/migrations")
        .run(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO agents (id, name, provider, model, api_key_ref) VALUES ('guard-agent', 'Guard test', 'anthropic', 'test', '')")
        .execute(&pool)
        .await
        .unwrap();
    seed_task(&pool, TASK_ID).await;
    pool
}

async fn seed_task(pool: &SqlitePool, id: &str) {
    task::create(
        pool,
        id,
        &NewScheduledTask {
            name: "Guard test".into(),
            agent_id: "guard-agent".into(),
            schedule_kind: "interval".into(),
            schedule_data: r#"{"minutes":10}"#.into(),
            prompt: "old prompt".into(),
            miss_policy: Some("run_once".into()),
            deliver_to_conv_id: None,
            preauth: Some("commands".into()),
            enabled: Some(1),
        },
        Some(DUE),
    )
    .await
    .unwrap();
}

fn triggers() -> [Trigger; 3] {
    [
        Trigger::Manual,
        Trigger::Scheduled {
            due_at: Some(DUE.into()),
        },
        Trigger::Boot {
            due_at: Some(DUE.into()),
        },
    ]
}

fn automatic_triggers(due_at: Option<&str>) -> [Trigger; 2] {
    [
        Trigger::Scheduled {
            due_at: due_at.map(str::to_owned),
        },
        Trigger::Boot {
            due_at: due_at.map(str::to_owned),
        },
    ]
}

async fn ready(pool: &SqlitePool, claims: &TaskRunClaims, trigger: Trigger) -> ClaimedTask {
    match admit(pool, claims, TASK_ID, trigger).await.unwrap() {
        Admission::Ready(claimed) => *claimed,
        Admission::Busy => panic!("task should be admitted, but was busy"),
        Admission::Skipped => panic!("task should be admitted, but was skipped"),
    }
}

async fn snapshot(pool: &SqlitePool) -> (serde_json::Value, i64, i64) {
    (
        serde_json::to_value(task::list(pool).await.unwrap()).unwrap(),
        sqlx::query_scalar("SELECT COUNT(*) FROM conversations")
            .fetch_one(pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT COUNT(*) FROM task_runs")
            .fetch_one(pool)
            .await
            .unwrap(),
    )
}

#[tokio::test]
async fn manual_scheduled_and_boot_share_the_same_claim_without_busy_side_effects() {
    let pool = pool().await;
    let claims = TaskRunClaims::default();
    let before = snapshot(&pool).await;

    for owner in triggers() {
        let held = ready(&pool, &claims, owner).await;
        for contender in triggers() {
            assert!(matches!(
                admit(&pool, &claims.clone(), TASK_ID, contender)
                    .await
                    .unwrap(),
                Admission::Busy
            ));
            assert_eq!(snapshot(&pool).await, before);
        }
        drop(held);
    }
    drop(ready(&pool, &claims, Trigger::Manual).await);
}

#[tokio::test]
async fn claims_for_different_tasks_do_not_block_each_other() {
    let pool = pool().await;
    seed_task(&pool, "other-task").await;
    let claims = TaskRunClaims::default();
    let held = ready(&pool, &claims, Trigger::Manual).await;
    let other = match admit(&pool, &claims, "other-task", Trigger::Manual)
        .await
        .unwrap()
    {
        Admission::Ready(claimed) => claimed,
        _ => panic!("an unrelated task must not inherit the first task's claim"),
    };
    assert_eq!(other.task.id, "other-task");
    drop(held);
    drop(ready(&pool, &claims, Trigger::Manual).await);
    assert!(matches!(
        admit(&pool, &claims, "other-task", Trigger::Manual)
            .await
            .unwrap(),
        Admission::Busy
    ));
    drop(other);
}

/// Mirrors the command-to-background handoff: returning the JoinHandle must not
/// release the claim that has moved into the spawned future.
fn spawn_claimed(
    claimed: ClaimedTask,
    started: oneshot::Sender<()>,
    finish: oneshot::Receiver<()>,
    fail: bool,
) -> tokio::task::JoinHandle<AppResult<()>> {
    tokio::spawn(async move {
        let _held = claimed;
        started.send(()).unwrap();
        finish.await.unwrap();
        if fail {
            Err(AppError::Internal("injected execution failure".into()))
        } else {
            Ok(())
        }
    })
}

#[tokio::test]
async fn spawned_claim_survives_entrypoint_return_and_releases_on_success_or_error() {
    let pool = pool().await;
    let claims = TaskRunClaims::default();
    for fail in [false, true] {
        let claimed = ready(&pool, &claims, Trigger::Manual).await;
        let (started_tx, started_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let worker = spawn_claimed(claimed, started_tx, finish_rx, fail);
        started_rx.await.unwrap();
        for trigger in triggers() {
            assert!(matches!(
                admit(&pool, &claims, TASK_ID, trigger).await.unwrap(),
                Admission::Busy
            ));
        }
        finish_tx.send(()).unwrap();
        assert_eq!(worker.await.unwrap().is_err(), fail);
        drop(ready(&pool, &claims, Trigger::Manual).await);
    }
}

#[tokio::test]
async fn aborting_the_execution_future_releases_its_claim() {
    let pool = pool().await;
    let claims = TaskRunClaims::default();
    let claimed = ready(&pool, &claims, Trigger::Manual).await;
    let (started_tx, started_rx) = oneshot::channel();
    let (_finish_tx, finish_rx) = oneshot::channel();
    let worker = spawn_claimed(claimed, started_tx, finish_rx, false);
    started_rx.await.unwrap();
    assert!(matches!(
        admit(&pool, &claims, TASK_ID, Trigger::Manual)
            .await
            .unwrap(),
        Admission::Busy
    ));
    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    drop(ready(&pool, &claims, Trigger::Manual).await);
}

#[tokio::test]
async fn cancelling_admission_while_awaiting_sqlite_releases_the_claim() {
    let pool = pool().await;
    let claims = TaskRunClaims::default();
    let connection = pool.acquire().await.unwrap();
    let mut pending = Box::pin(admit(&pool, &claims, TASK_ID, Trigger::Manual));
    std::future::poll_fn(|cx| {
        assert!(pending.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert!(claims.try_claim(TASK_ID).is_none());
    drop(pending);
    drop(connection);
    drop(ready(&pool, &claims, Trigger::Manual).await);
}

#[tokio::test]
async fn admission_claims_before_reading_and_loads_current_configuration_and_binding() {
    let pool = pool().await;
    let claims = TaskRunClaims::default();
    let stale = task::get_by_id(&pool, TASK_ID).await.unwrap().unwrap();
    let mut connection = pool.acquire().await.unwrap();
    let mut pending = Box::pin(admit(
        &pool,
        &claims,
        TASK_ID,
        Trigger::Boot {
            due_at: stale.next_run.clone(),
        },
    ));
    // The sole SQLite connection is held, so the first poll can acquire the
    // task claim but cannot finish reading the row. No sleep or timing guess.
    std::future::poll_fn(|cx| {
        assert!(pending.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert!(
        claims.try_claim(TASK_ID).is_none(),
        "the task must already be claimed while its fresh SQLite read is pending"
    );
    assert!(matches!(
        admit(&pool, &claims, TASK_ID, Trigger::Manual)
            .await
            .unwrap(),
        Admission::Busy
    ));
    sqlx::query("INSERT INTO conversations (id, agent_id, title) VALUES ('fresh-conversation', 'guard-agent', 'Current carrier')")
        .execute(&mut *connection).await.unwrap();
    sqlx::query("UPDATE scheduled_tasks SET prompt = 'current prompt', preauth = 'none', target_conv_id = 'fresh-conversation', miss_policy = 'skip' WHERE id = ?")
        .bind(TASK_ID).execute(&mut *connection).await.unwrap();
    drop(connection);

    let Admission::Ready(current) = pending.await.unwrap() else {
        panic!("the unchanged due occurrence should still be admitted");
    };
    assert_eq!(stale.prompt, "old prompt");
    assert_eq!(stale.preauth, "commands");
    assert!(stale.target_conv_id.is_none());
    assert_eq!(current.task.prompt, "current prompt");
    assert_eq!(current.task.preauth, "none");
    assert_eq!(
        current.task.target_conv_id.as_deref(),
        Some("fresh-conversation")
    );
    assert_eq!(current.task.miss_policy, "skip");
    assert!(matches!(current.trigger, Trigger::Boot { .. }));
}

#[tokio::test]
async fn old_due_snapshots_do_not_replay_after_progression_or_once_completion() {
    for (next_run, enabled, once) in [
        (Some(FUTURE), None, false),
        (None, Some(0), true),
        (Some(LATER_DUE), None, false),
    ] {
        let pool = pool().await;
        if once {
            sqlx::query("UPDATE scheduled_tasks SET schedule_kind = 'once', schedule_data = '{\"at\":\"2000-01-01 00:00:00\"}' WHERE id = ?")
                .bind(TASK_ID).execute(&pool).await.unwrap();
        }
        let claims = TaskRunClaims::default();
        let held = ready(&pool, &claims, automatic_triggers(Some(DUE))[0].clone()).await;
        assert!(
            task::schedule_next_if_current(&pool, &held.task, next_run, enabled)
                .await
                .unwrap()
        );
        drop(held);
        let after_progression = snapshot(&pool).await;
        for trigger in automatic_triggers(Some(DUE)) {
            assert!(matches!(
                admit(&pool, &claims, TASK_ID, trigger).await.unwrap(),
                Admission::Skipped
            ));
        }
        assert_eq!(snapshot(&pool).await, after_progression);
        // Explicit manual runs stay independent of enabled/next_run.
        drop(ready(&pool, &claims, Trigger::Manual).await);
        if next_run == Some(LATER_DUE) {
            drop(
                ready(
                    &pool,
                    &claims,
                    automatic_triggers(Some(LATER_DUE))[0].clone(),
                )
                .await,
            );
        }
    }
}

#[tokio::test]
async fn disabled_unscheduled_and_not_yet_due_tasks_are_skipped_without_side_effects() {
    let pool = pool().await;
    let claims = TaskRunClaims::default();
    for (enabled, next_run) in [(0, Some(DUE)), (1, None), (1, Some(FUTURE))] {
        sqlx::query("UPDATE scheduled_tasks SET enabled = ?, next_run = ? WHERE id = ?")
            .bind(enabled)
            .bind(next_run)
            .bind(TASK_ID)
            .execute(&pool)
            .await
            .unwrap();
        let before = snapshot(&pool).await;
        for trigger in automatic_triggers(next_run) {
            assert!(matches!(
                admit(&pool, &claims, TASK_ID, trigger).await.unwrap(),
                Admission::Skipped
            ));
        }
        assert_eq!(snapshot(&pool).await, before);
        drop(ready(&pool, &claims, Trigger::Manual).await);
    }
}

#[tokio::test]
async fn deleted_tasks_skip_automatic_work_and_report_manual_not_found() {
    let pool = pool().await;
    let claims = TaskRunClaims::default();
    task::delete(&pool, TASK_ID).await.unwrap();
    let before = snapshot(&pool).await;
    for trigger in automatic_triggers(Some(DUE)) {
        assert!(matches!(
            admit(&pool, &claims, TASK_ID, trigger).await.unwrap(),
            Admission::Skipped
        ));
    }
    match admit(&pool, &claims, TASK_ID, Trigger::Manual).await {
        Err(AppError::NotFound { resource, id }) => {
            assert_eq!(resource, "scheduled_task");
            assert_eq!(id, TASK_ID);
        }
        _ => panic!("a deleted manual task must report NotFound"),
    }
    assert_eq!(snapshot(&pool).await, before);
    seed_task(&pool, TASK_ID).await;
    drop(ready(&pool, &claims, Trigger::Manual).await);
}

#[tokio::test]
async fn database_read_errors_fail_closed_and_release_the_claim() {
    let pool = pool().await;
    let claims = TaskRunClaims::default();
    sqlx::query("ALTER TABLE scheduled_tasks RENAME TO unavailable_tasks")
        .execute(&pool)
        .await
        .unwrap();
    for trigger in triggers() {
        assert!(admit(&pool, &claims, TASK_ID, trigger).await.is_err());
        let released = claims
            .try_claim(TASK_ID)
            .expect("query failure must not leave the task permanently busy");
        drop(released);
    }
    sqlx::query("ALTER TABLE unavailable_tasks RENAME TO scheduled_tasks")
        .execute(&pool)
        .await
        .unwrap();
    drop(ready(&pool, &claims, Trigger::Manual).await);
}

#[tokio::test]
async fn overlapping_triggers_create_one_carrier_and_one_run_even_after_carrier_deletion() {
    for deleted_carrier in [false, true] {
        let pool = pool().await;
        if deleted_carrier {
            let old = task::get_by_id(&pool, TASK_ID).await.unwrap().unwrap();
            let carrier = task::ensure_target_conversation(&pool, &old).await.unwrap();
            conversation::delete(&pool, &carrier.id).await.unwrap();
        }
        let claims = TaskRunClaims::default();
        let claimed = ready(&pool, &claims, automatic_triggers(Some(DUE))[0].clone()).await;
        let worker_pool = pool.clone();
        let (started_tx, started_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let worker = tokio::spawn(async move {
            let carrier = task::ensure_target_conversation(&worker_pool, &claimed.task)
                .await
                .unwrap();
            task::insert_run(&worker_pool, "winner-run", &claimed.task.id, &carrier.id)
                .await
                .unwrap();
            started_tx.send(carrier.id).unwrap();
            finish_rx.await.unwrap();
            task::finish_run(&worker_pool, "winner-run", "done", Some("result"), None)
                .await
                .unwrap();
            assert!(task::schedule_next_if_current(
                &worker_pool,
                &claimed.task,
                Some(FUTURE),
                None,
            )
            .await
            .unwrap());
            drop(claimed);
        });
        let carrier_id = started_rx.await.unwrap();
        let while_running = snapshot(&pool).await;
        assert_eq!(while_running.1, 1);
        assert_eq!(while_running.2, 1);
        for trigger in triggers() {
            assert!(matches!(
                admit(&pool, &claims, TASK_ID, trigger).await.unwrap(),
                Admission::Busy
            ));
        }
        assert_eq!(snapshot(&pool).await, while_running);
        let current = task::get_by_id(&pool, TASK_ID).await.unwrap().unwrap();
        assert_eq!(current.target_conv_id.as_deref(), Some(carrier_id.as_str()));

        finish_tx.send(()).unwrap();
        worker.await.unwrap();
        for trigger in automatic_triggers(Some(DUE)) {
            assert!(matches!(
                admit(&pool, &claims, TASK_ID, trigger).await.unwrap(),
                Admission::Skipped
            ));
        }
        let after = snapshot(&pool).await;
        assert_eq!(after.1, 1, "stale triggers must not leave extra carriers");
        assert_eq!(after.2, 1, "stale triggers must not start another run");
        let runs = task::list_runs(&pool, TASK_ID, 10).await.unwrap();
        assert_eq!(runs[0].status, "done");
        assert_eq!(runs[0].conv_id.as_deref(), Some(carrier_id.as_str()));
    }
}
