//! Regression coverage for the persisted consumption boundary after a channel
//! runtime ends or the process restarts. All assertions use real SQLite rows.

use super::*;
use crate::db::models::NewMessage;

struct Fixture {
    pool: SqlitePool,
}

impl Fixture {
    async fn new() -> Self {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::migrate!("./src/db/migrations")
            .run(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO agents (id, name, provider, model, system_prompt, api_key_ref, temperature, max_tokens, extra_params, sort_order, cache_prompt) VALUES ('agent', 'Alice', 'openai', 'test', '', '', 0.7, 1024, '{}', 0, 0)")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO projects (id, name) VALUES ('project', 'test')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO project_agents (project_id, agent_id, role) VALUES ('project', 'agent', 'member')")
            .execute(&pool).await.unwrap();
        for (id, kind, router_mode) in [("channel", "channel", 1), ("other", "chat", 0)] {
            sqlx::query("INSERT INTO conversations (id, agent_id, title, kind, project_id, router_mode) VALUES (?, 'agent', 'test', ?, 'project', ?)")
                .bind(id).bind(kind).bind(router_mode).execute(&pool).await.unwrap();
        }
        Self { pool }
    }

    async fn message(&self, conv: &str, id: &str, role: &str, content: &str) {
        repo::message::create(
            &self.pool,
            id,
            &NewMessage {
                conversation_id: conv.into(),
                role: role.into(),
                content: content.into(),
                token_count: None,
                error: None,
                model: None,
            },
        )
        .await
        .unwrap();
    }

    async fn decision(&self, head: &str) {
        repo::session_event::append(
            &self.pool,
            "channel",
            "router_decision",
            "agent:router",
            Some(head),
            None,
            r#"{"v":1,"phase":"completed","action":"workflow"}"#,
        )
        .await
        .unwrap();
    }

    async fn mention(&self, head: &str) {
        // Use the actual channel emitter: turn_id is chain:{head}, while
        // message_id is the user anchor. A handcrafted turn_id=head fixture
        // would conceal the production regression.
        super::super::emit_mention(
            &self.pool,
            "channel",
            head,
            &super::super::Hop {
                agent_id: "agent".into(),
            },
            1,
            0,
        )
        .await;
        let events = repo::session_event::list_by_session(&self.pool, "channel", None)
            .await
            .unwrap();
        let emitted = events.last().unwrap();
        assert_eq!(emitted.kind, "channel_mention");
        assert_eq!(emitted.turn_id, Some(format!("chain:{head}")));
        assert_eq!(emitted.message_id.as_deref(), Some(head));
    }

    async fn ended(&self, head: &str, termination: &str) {
        let payload = serde_json::json!({
            "v": 1, "termination": termination, "rounds": 1,
            "usage": {"prompt_tokens": 120, "completion_tokens": 64, "cached_tokens": 0}
        });
        repo::session_event::append(
            &self.pool,
            "channel",
            "turn_ended",
            "agent:agent",
            Some(head),
            None,
            &payload.to_string(),
        )
        .await
        .unwrap();
    }

    async fn user_fact(&self, conv: &str, message: &str, actor: &str) {
        repo::session_event::append(
            &self.pool,
            conv,
            "user_message",
            actor,
            Some(message),
            Some(message),
            r#"{"v":1,"content":"user input","content_blocks":[]}"#,
        )
        .await
        .unwrap();
    }

    async fn migrate_legacy_channel(&self) -> i64 {
        sqlx::query("UPDATE conversations SET router_mode = 0 WHERE id = 'channel'")
            .execute(&self.pool)
            .await
            .unwrap();
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        assert!(
            crate::db::channel_router_migration::upgrade_channel_on(&mut tx, "channel")
                .await
                .unwrap()
        );
        tx.commit().await.unwrap();
        sqlx::query_scalar(
            "SELECT seq FROM session_events WHERE session_id = 'channel' AND kind = 'channel_router_migrated' ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn event_snapshot(&self) -> Vec<serde_json::Value> {
        let mut snapshot = Vec::new();
        for conv in ["channel", "other"] {
            for event in repo::session_event::list_by_session(&self.pool, conv, None)
                .await
                .unwrap()
            {
                // Compare every persisted column, including the original raw
                // payload bytes, rather than only the interpreted event kind.
                snapshot.push(serde_json::json!([
                    event.id,
                    event.session_id,
                    event.seq,
                    event.kind,
                    event.actor,
                    event.turn_id,
                    event.message_id,
                    event.payload,
                    event.created_at
                ]));
            }
        }
        snapshot
    }

    async fn assert_unmentioned_backlog(&self, expected: &[&str]) {
        let before = self.event_snapshot().await;
        let members = repo::project::list_member_profiles(&self.pool, "project")
            .await
            .unwrap();
        // Repeating the cold read must not advance the watermark or manufacture
        // an event. Only the caller's actual dispatch may consume these inputs.
        for _ in 0..2 {
            let pending = pending_anchors(&self.pool, "channel").await.unwrap();
            assert_eq!(
                pending
                    .iter()
                    .map(|anchor| anchor.message_id.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(batch_mentions(&self.pool, &pending, &members)
                .await
                .unwrap()
                .is_empty());
        }
        assert_eq!(self.event_snapshot().await, before);
    }
}

#[tokio::test]
async fn pending_anchors_completed_mention_does_not_reroute_the_next_request() {
    let f = Fixture::new().await;
    f.message("channel", "router-head", "user", "first task")
        .await;
    f.decision("router-head").await;
    f.message("channel", "mentioned", "user", "@Alice old task")
        .await;
    f.mention("mentioned").await;
    f.message("channel", "answer", "assistant", "old task completed")
        .await;
    f.ended("mentioned", "stop").await;
    f.message("channel", "next", "user", "route this new task")
        .await;

    f.assert_unmentioned_backlog(&["next"]).await;
}

#[tokio::test]
async fn pending_anchors_stopped_mention_does_not_reappear_without_an_answer() {
    let f = Fixture::new().await;
    f.message("channel", "router-head", "user", "first task")
        .await;
    f.decision("router-head").await;
    f.message("channel", "stopped", "user", "@Alice stop this task")
        .await;
    f.mention("stopped").await;
    // Cancellation before the first text chunk leaves no assistant message;
    // the real mention still proves that this user request was dispatched.
    f.ended("stopped", "abort").await;
    f.message("channel", "next", "user", "route a different task")
        .await;

    f.assert_unmentioned_backlog(&["next"]).await;
}

#[tokio::test]
async fn pending_anchors_late_reports_keep_new_input_after_the_latest_mention() {
    let f = Fixture::new().await;
    f.message("channel", "router-head", "user", "first task")
        .await;
    f.decision("router-head").await;
    f.message("channel", "mentioned", "user", "@Alice second task")
        .await;
    f.mention("mentioned").await;
    f.message("channel", "next-1", "user", "new instruction")
        .await;
    f.message("channel", "next-2", "user", "more new instruction")
        .await;
    f.message("channel", "late-answer", "assistant", "second task done")
        .await;
    f.ended("mentioned", "stop").await;
    // A later event for an older Router trigger must neither regress to that
    // old trigger nor advance past pending input based on report arrival time.
    f.decision("router-head").await;
    f.message("channel", "late-report", "assistant", "first task done")
        .await;

    f.assert_unmentioned_backlog(&["next-1", "next-2"]).await;
}

#[tokio::test]
async fn pending_anchors_mentions_work_without_an_earlier_router_decision() {
    let f = Fixture::new().await;
    f.message("channel", "mentioned", "user", "@Alice first task")
        .await;
    f.mention("mentioned").await;
    f.ended("mentioned", "abort").await;
    f.message("channel", "next", "user", "new unmentioned task")
        .await;

    f.assert_unmentioned_backlog(&["next"]).await;
}

#[tokio::test]
async fn pending_anchors_only_accepts_the_kind_specific_user_anchor_in_this_channel() {
    let f = Fixture::new().await;
    f.message("channel", "router-head", "user", "first task")
        .await;
    f.decision("router-head").await;
    f.message("channel", "next", "user", "still pending").await;
    f.message("other", "foreign", "user", "another channel")
        .await;
    f.message("channel", "assistant", "assistant", "not a user anchor")
        .await;
    for (session, kind, turn, message) in [
        ("channel", "router_decision", "foreign", "next"),
        ("channel", "channel_mention", "next", "assistant"),
        ("other", "channel_mention", "chain:next", "next"),
    ] {
        repo::session_event::append(
            &f.pool,
            session,
            kind,
            "system",
            Some(turn),
            Some(message),
            r#"{"v":1}"#,
        )
        .await
        .unwrap();
    }

    f.assert_unmentioned_backlog(&["next"]).await;
}

#[tokio::test]
async fn pending_anchors_upgrade_preserves_old_mentions_without_replaying_them() {
    let f = Fixture::new().await;
    f.message("channel", "legacy", "user", "@Alice old unfinished task")
        .await;
    f.user_fact("channel", "legacy", "user").await;
    let historical = f.event_snapshot().await;
    f.migrate_legacy_channel().await;
    f.assert_unmentioned_backlog(&[]).await;
    f.message("channel", "new", "user", "a new task for Router")
        .await;
    f.user_fact("channel", "new", "user").await;

    f.assert_unmentioned_backlog(&["new"]).await;
    let after = f.event_snapshot().await;
    assert_eq!(&after[..historical.len()], historical.as_slice());
}

#[tokio::test]
async fn pending_anchors_deleted_upgrade_anchor_and_reused_rowid_keep_only_new_input() {
    let f = Fixture::new().await;
    f.message(
        "channel",
        "old-earlier",
        "user",
        "old unfinished instruction",
    )
    .await;
    f.user_fact("channel", "old-earlier", "user").await;
    f.message(
        "channel",
        "old-boundary",
        "user",
        "@Alice old last instruction",
    )
    .await;
    let old_rowid: i64 = sqlx::query_scalar("SELECT rowid FROM messages WHERE id = 'old-boundary'")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    f.migrate_legacy_channel().await;
    sqlx::query("DELETE FROM messages WHERE id = 'old-boundary'")
        .execute(&f.pool)
        .await
        .unwrap();
    f.message("channel", "new", "user", "a fresh request").await;
    let new_rowid: i64 = sqlx::query_scalar("SELECT rowid FROM messages WHERE id = 'new'")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        old_rowid, new_rowid,
        "fixture must exercise actual SQLite rowid reuse"
    );
    f.user_fact("channel", "new", "user").await;
    // Its message row is gone; the immutable migration seq still excludes all
    // historical messages, including those without a dispatch event.
    f.message("channel", "late", "assistant", "a late old report @Alice")
        .await;
    f.assert_unmentioned_backlog(&["new"]).await;
}

#[tokio::test]
async fn pending_anchors_post_upgrade_backfill_and_foreign_facts_never_create_work() {
    let f = Fixture::new().await;
    f.message("channel", "legacy", "user", "@Alice old unfinished task")
        .await;
    f.user_fact("channel", "legacy", "user").await;
    let boundary = f.migrate_legacy_channel().await;
    // Delete the high-water message so the seq/actor filter is independently
    // required, rather than the rowid anchor concealing a backfill regression.
    sqlx::query("DELETE FROM messages WHERE id = 'legacy'")
        .execute(&f.pool)
        .await
        .unwrap();
    f.message(
        "channel",
        "historical-restored",
        "user",
        "@Alice restored history",
    )
    .await;
    f.user_fact(
        "channel",
        "historical-restored",
        repo::session_event::BACKFILL_ACTOR,
    )
    .await;
    f.message(
        "channel",
        "foreign-fact",
        "user",
        "@Alice not a local input",
    )
    .await;
    f.user_fact("other", "foreign-fact", "user").await;
    f.message("channel", "new", "user", "a real new task").await;
    f.user_fact("channel", "new", "user").await;
    let backfill_seq: i64 = sqlx::query_scalar(
        "SELECT seq FROM session_events WHERE session_id = 'channel' AND actor = ? ORDER BY seq DESC LIMIT 1",
    ).bind(repo::session_event::BACKFILL_ACTOR).fetch_one(&f.pool).await.unwrap();
    assert!(backfill_seq > boundary);
    f.assert_unmentioned_backlog(&["new"]).await;
}

#[tokio::test]
async fn pending_anchors_empty_upgrade_boundary_does_not_let_late_reports_hide_new_input() {
    let f = Fixture::new().await;
    f.migrate_legacy_channel().await;
    f.message("channel", "new", "user", "a new task").await;
    f.user_fact("channel", "new", "user").await;
    f.message("channel", "late-report", "assistant", "old report @Alice")
        .await;
    f.assert_unmentioned_backlog(&["new"]).await;
}

#[tokio::test]
async fn pending_anchors_member_reply_mentions_never_create_another_user_request() {
    let f = Fixture::new().await;
    f.message("channel", "mentioned", "user", "@Alice do this task")
        .await;
    f.mention("mentioned").await;
    f.message(
        "channel",
        "answer",
        "assistant",
        "@Alice please take another turn",
    )
    .await;
    f.ended("mentioned", "stop").await;
    f.assert_unmentioned_backlog(&[]).await;
}
