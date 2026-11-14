use std::borrow::Cow;

use sqlx::migrate::Migrator;
use sqlx::{Row, SqlitePool};

use super::*;
use crate::db::migration_guard;
use crate::harness::derive::derive_history;

fn current() -> Migrator {
    sqlx::migrate!("./src/db/migrations")
}

async fn legacy_database() -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    Migrator {
        migrations: Cow::Owned(
            current()
                .iter()
                .filter(|m| m.version <= 65)
                .cloned()
                .collect(),
        ),
        ..Migrator::DEFAULT
    }
    .run(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(
        r#"INSERT INTO agents (id,name,provider,model,api_key_ref) VALUES ('member','Member','custom','','');
         INSERT INTO projects (id,name) VALUES ('old','Old'),('empty','Empty'),('archived','Archived'),('router','Router');
         INSERT INTO project_agents (project_id,agent_id,role) VALUES ('old','member','coordinator');
         INSERT INTO conversations (id,agent_id,kind,project_id,router_mode,archived_at) VALUES
           ('old','member','channel','old',0,NULL),
           ('empty','member','channel','empty',0,NULL),
           ('archived','member','channel','archived',0,'2026-11-01 00:00:00'),
           ('router','member','channel','router',1,NULL),
           ('private','member','chat','old',0,NULL);
         INSERT INTO messages (id,conversation_id,role,content) VALUES
           ('old-user','old','user','未完成的旧任务'),('old-answer','old','assistant','旧选举投票原文'),
           ('private-user','private','user','私人对话');
         INSERT INTO session_events (session_id,seq,kind,actor,turn_id,message_id,payload) VALUES
           ('old',1,'channel_election','system','election:old-user',NULL,'{ "v": 1, "phase": "started" }'),
           ('old',2,'channel_coordinator','system',NULL,NULL,'{ "v": 1, "action": "appointed", "agent_id": "member" }');"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    pool
}

async fn snapshot(pool: &SqlitePool, query: &str) -> Vec<Vec<String>> {
    sqlx::query(query)
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (0..row.len())
                .map(|i| {
                    row.try_get::<Option<String>, _>(i)
                        .unwrap()
                        .unwrap_or_else(|| "<NULL>".into())
                })
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn router_upgrade_preserves_history_and_only_appends_cutover_facts() {
    let pool = legacy_database().await;
    let old_events = snapshot(&pool, "SELECT CAST(id AS TEXT),session_id,CAST(seq AS TEXT),kind,actor,turn_id,message_id,payload,created_at FROM session_events ORDER BY id").await;
    let messages = snapshot(&pool, "SELECT id,conversation_id,role,content,content_blocks,created_at FROM messages ORDER BY rowid").await;
    let roles = snapshot(
        &pool,
        "SELECT project_id,agent_id,role FROM project_agents ORDER BY project_id,agent_id",
    )
    .await;
    migration_guard::run(&pool, &current()).await.unwrap();
    assert_eq!(old_events, snapshot(&pool, "SELECT CAST(id AS TEXT),session_id,CAST(seq AS TEXT),kind,actor,turn_id,message_id,payload,created_at FROM session_events WHERE id<=2 ORDER BY id").await);
    assert_eq!(messages, snapshot(&pool, "SELECT id,conversation_id,role,content,content_blocks,created_at FROM messages ORDER BY rowid").await);
    assert_eq!(
        roles,
        snapshot(
            &pool,
            "SELECT project_id,agent_id,role FROM project_agents ORDER BY project_id,agent_id"
        )
        .await
    );
    let modes: Vec<(String, i32)> =
        sqlx::query_as("SELECT id,router_mode FROM conversations ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        modes,
        vec![
            ("archived".into(), 1),
            ("empty".into(), 1),
            ("old".into(), 1),
            ("private".into(), 0),
            ("router".into(), 1)
        ]
    );
    let events = session_event::list_by_session(&pool, "old", None)
        .await
        .unwrap();
    assert_eq!(events.len(), 3);
    let cutover = &events[2];
    assert_eq!(cutover.kind, kind::CHANNEL_ROUTER_MIGRATED);
    assert_eq!(cutover.seq, 3);
    assert_eq!(cutover.actor, "system:router_upgrade");
    assert_eq!(cutover.turn_id, None);
    assert_eq!(cutover.message_id.as_deref(), Some("old-user"));
    let payload: ChannelRouterMigratedPayload = serde_json::from_str(&cutover.payload).unwrap();
    assert_eq!(payload.migration_version, 66);
    assert_eq!(payload.project_id.as_deref(), Some("old"));
    assert_eq!(payload.history_policy, "preserve_without_replay");
    assert!(
        derive_history(&events).issues.is_empty(),
        "upgrade is a known non-message fact"
    );
    assert!(session_event::list_by_session(&pool, "router", None)
        .await
        .unwrap()
        .is_empty());
    let empty = session_event::list_by_session(&pool, "empty", None)
        .await
        .unwrap();
    assert_eq!(empty[0].message_id, None);
    let routers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channel_routers")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        routers, 0,
        "upgrade needs no model, credentials, or synthetic Router Agent"
    );
    let before_restart = snapshot(&pool, "SELECT CAST(id AS TEXT),session_id,CAST(seq AS TEXT),payload,created_at FROM session_events ORDER BY id").await;
    migration_guard::run(&pool, &current()).await.unwrap();
    assert_eq!(before_restart, snapshot(&pool, "SELECT CAST(id AS TEXT),session_id,CAST(seq AS TEXT),payload,created_at FROM session_events ORDER BY id").await);
    let private_mode: i32 =
        sqlx::query_scalar("SELECT router_mode FROM conversations WHERE id='private'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(private_mode, 0);
}

#[tokio::test]
async fn router_upgrade_failure_rolls_back_events_modes_and_migration_registration() {
    let pool = legacy_database().await;
    sqlx::raw_sql("CREATE TRIGGER fail_router_upgrade BEFORE UPDATE OF router_mode ON conversations WHEN NEW.id='old' BEGIN SELECT RAISE(ABORT,'simulated storage failure'); END;").execute(&pool).await.unwrap();
    assert!(migration_guard::run(&pool, &current()).await.is_err());
    let markers: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM session_events WHERE kind='channel_router_migrated'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    let mode: i32 = sqlx::query_scalar("SELECT router_mode FROM conversations WHERE id='old'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((markers, version, mode), (0, 65, 0));
    sqlx::query("DROP TRIGGER fail_router_upgrade")
        .execute(&pool)
        .await
        .unwrap();
    migration_guard::run(&pool, &current()).await.unwrap();
    assert_eq!(
        session_event::list_by_session(&pool, "old", None)
            .await
            .unwrap()
            .len(),
        3
    );
}

#[tokio::test]
async fn router_upgrade_runtime_repair_matches_sql_migration_and_is_idempotent() {
    let pool = legacy_database().await;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    assert!(upgrade_channel_on(&mut tx, "old").await.unwrap());
    assert!(!upgrade_channel_on(&mut tx, "old").await.unwrap());
    assert!(!upgrade_channel_on(&mut tx, "private").await.unwrap());
    assert!(!upgrade_channel_on(&mut tx, "missing").await.unwrap());
    tx.commit().await.unwrap();
    let before = session_event::list_by_session(&pool, "old", None)
        .await
        .unwrap();
    assert_eq!(before.len(), 3);
    let actual: serde_json::Value = serde_json::from_str(&before[2].payload).unwrap();
    migration_guard::run(&pool, &current()).await.unwrap();
    assert_eq!(
        session_event::list_by_session(&pool, "old", None)
            .await
            .unwrap()
            .len(),
        3
    );
    let other = legacy_database().await;
    migration_guard::run(&other, &current()).await.unwrap();
    let expected_events = session_event::list_by_session(&other, "old", None)
        .await
        .unwrap();
    let expected: serde_json::Value = serde_json::from_str(&expected_events[2].payload).unwrap();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn router_upgrade_backfills_eventless_history_before_the_execution_boundary() {
    let pool = legacy_database().await;
    sqlx::raw_sql(
        "INSERT INTO messages (id,conversation_id,role,content) VALUES
         ('legacy-question','empty','user','旧任务原文'),
         ('legacy-reply','empty','assistant','旧答复原文'),
         ('legacy-pending','empty','user','尚未完成的旧任务');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = snapshot(
        &pool,
        "SELECT id,content,created_at FROM messages WHERE conversation_id='empty' ORDER BY rowid",
    )
    .await;
    migration_guard::run(&pool, &current()).await.unwrap();
    let events = session_event::list_by_session(&pool, "empty", None)
        .await
        .unwrap();
    let last = events.last().unwrap();
    assert_eq!(last.kind, kind::CHANNEL_ROUTER_MIGRATED);
    assert!(events[..events.len() - 1]
        .iter()
        .all(|event| event.actor == session_event::BACKFILL_ACTOR));
    let derived = derive_history(&events);
    assert!(derived.issues.is_empty());
    assert_eq!(
        derived
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        vec!["旧任务原文", "旧答复原文", "尚未完成的旧任务"]
    );
    assert_eq!(before, snapshot(&pool, "SELECT id,content,created_at FROM messages WHERE conversation_id='empty' ORDER BY rowid").await);
    let count = events.len();
    let report = crate::harness::backfill::backfill_legacy_sessions(&pool).await;
    assert_eq!(report.failed, 0);
    assert_eq!(
        session_event::list_by_session(&pool, "empty", None)
            .await
            .unwrap()
            .len(),
        count,
        "later boot backfill cannot rewrite the frozen historical prefix"
    );
    migration_guard::run(&pool, &current()).await.unwrap();
    assert_eq!(
        session_event::list_by_session(&pool, "empty", None)
            .await
            .unwrap()
            .len(),
        count
    );
}

#[tokio::test]
async fn router_upgrade_marker_is_a_non_turn_fact_in_pagination() {
    let pool = legacy_database().await;
    migration_guard::run(&pool, &current()).await.unwrap();
    assert_eq!(
        session_event::count_turns_before(&pool, "old", i64::MAX)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        session_event::count_turns_before(&pool, "empty", i64::MAX)
            .await
            .unwrap(),
        0
    );
}
