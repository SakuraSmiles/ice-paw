use super::*;
use crate::db::models::NewMessage;

async fn pool() -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!("./src/db/migrations")
        .run(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO agents (id, name, provider, model, system_prompt, api_key_ref, temperature, max_tokens, extra_params, sort_order, cache_prompt) VALUES ('agent', 'test', 'openai', 'test', '', '', 0.7, 1024, '{}', 0, 0)")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO projects (id, name) VALUES ('project', 'test')")
        .execute(&pool)
        .await
        .unwrap();
    for (id, kind) in [("channel", "channel"), ("system", "router")] {
        sqlx::query("INSERT INTO conversations (id, agent_id, title, kind, project_id) VALUES (?, 'agent', 'test', ?, 'project')")
            .bind(id).bind(kind).execute(&pool).await.unwrap();
    }
    pool
}

async fn message(pool: &SqlitePool, id: &str, role: &str, text: &str) {
    repo::message::create(
        pool,
        id,
        &NewMessage {
            conversation_id: "channel".into(),
            role: role.into(),
            content: text.into(),
            token_count: None,
            error: None,
            model: None,
        },
    )
    .await
    .unwrap();
}

#[test]
fn consumption_claim_serializes_same_channel_but_not_other_channels() {
    let a = ConsumeClaim::acquire("claim-a").unwrap();
    assert!(ConsumeClaim::acquire("claim-a").is_none());
    let b = ConsumeClaim::acquire("claim-b").unwrap();
    drop(a);
    assert!(ConsumeClaim::acquire("claim-a").is_some());
    drop(b);
}

#[tokio::test]
async fn late_report_does_not_consume_a_newer_user_message_after_restart() {
    let pool = pool().await;
    message(&pool, "request-1", "user", "first task").await;
    repo::session_event::append(
        &pool,
        "channel",
        "router_decision",
        "system",
        Some("request-1"),
        None,
        r#"{"phase":"dispatched"}"#,
    )
    .await
    .unwrap();
    message(&pool, "request-2", "user", "second task").await;
    message(&pool, "late-report", "assistant", "first task completed").await;
    let pending = pending_anchors(&pool, "channel").await.unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|p| p.message_id.as_str())
            .collect::<Vec<_>>(),
        ["request-2"]
    );
}

#[tokio::test]
async fn failed_or_gated_request_is_not_automatically_retried_after_restart() {
    let pool = pool().await;
    message(&pool, "request", "user", "hello").await;
    repo::session_event::append(
        &pool,
        "channel",
        "router_decision",
        "system",
        Some("request"),
        None,
        r#"{"phase":"completed","action":"gate"}"#,
    )
    .await
    .unwrap();
    assert!(pending_anchors(&pool, "channel").await.unwrap().is_empty());
}

#[tokio::test]
async fn system_audit_copy_does_not_appear_twice_in_project_timeline() {
    let pool = pool().await;
    for id in ["channel", "system"] {
        repo::session_event::append(
            &pool,
            id,
            "router_decision",
            "system",
            Some("request"),
            None,
            r#"{"phase":"planned"}"#,
        )
        .await
        .unwrap();
    }
    let tail = repo::project_ledger::list_project_events_tail(&pool, "project", None, 20)
        .await
        .unwrap();
    let incremental = repo::project_ledger::list_project_events_after(&pool, "project", None, 20)
        .await
        .unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(incremental.len(), 1);
    assert_eq!(tail[0].session_id, "channel");
    assert_eq!(incremental[0].id, tail[0].id);
    assert_eq!(
        repo::session_event::list_by_session(&pool, "system", None)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn attachment_only_input_never_becomes_an_empty_or_greeting_request() {
    let pool = pool().await;
    message(&pool, "image", "user", "").await;
    let blocks = serde_json::json!([{"type":"image","media_type":"image/png","data":"test"}]);
    // Use the protocol's actual shape so parse failures cannot falsely pass.
    let block: ContentBlock = serde_json::from_value(blocks[0].clone()).unwrap();
    repo::message::update_content_blocks(
        &pool,
        "image",
        &serde_json::to_string(&vec![block]).unwrap(),
    )
    .await
    .unwrap();
    let anchors = repo::message::list_turn_anchors(&pool, "channel")
        .await
        .unwrap();
    let text = input_text(&pool, &anchors).await.unwrap();
    assert!(text.contains("图片或文件"));
}

#[test]
fn empty_success_is_not_reported_as_accepted_work() {
    let summary = TurnSummary {
        finish_reason: "stop".into(),
        error: None,
        final_text: " ".into(),
        rounds: 1,
        usage: None,
    };
    assert!(completion_text("Alice", "task", Some(&summary)).starts_with("【异步委派异常结束】"));
    assert!(completion_text("Alice", "task", None).contains("未收到完成信号"));
}

#[test]
fn successful_work_is_submitted_for_user_acceptance_not_self_certified() {
    let summary = TurnSummary {
        finish_reason: "stop".into(),
        error: None,
        final_text: "result".into(),
        rounds: 1,
        usage: None,
    };
    let report = completion_text("Alice", "task", Some(&summary));
    assert!(report.contains("待你验收"));
    assert!(report.contains("result"));
}

#[tokio::test]
async fn report_projection_and_replay_keep_the_same_source_without_replacing_history() {
    let pool = pool().await;
    message(&pool, "request", "user", "task").await;
    let ctx = EventCtx::new("channel", "request", "agent").with_sender_name(Some("Router".into()));
    let source = IncomingSourceMeta {
        source_conversation_id: "child".into(),
        source_conversation_title: "Task".into(),
        source_agent_name: "Worker".into(),
    };
    persist_report(&pool, &ctx, "report-1", "first report", Some(&source))
        .await
        .unwrap();
    let original = repo::session_event::list_by_session(&pool, "channel", None)
        .await
        .unwrap();
    persist_report(&pool, &ctx, "report-2", "follow-up report", Some(&source))
        .await
        .unwrap();
    let events = repo::session_event::list_by_session(&pool, "channel", None)
        .await
        .unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].payload, original[0].payload);
    assert_eq!(events[0].id, original[0].id);
    let first: event_log::AssistantMessagePayload =
        serde_json::from_str(&events[0].payload).unwrap();
    assert_eq!(first.incoming_source, Some(source));
    assert_eq!(first.content, "first report");
    assert!(events[1].seq > events[0].seq);
}

#[tokio::test]
async fn report_audit_failure_does_not_leave_an_untraceable_message() {
    let pool = pool().await;
    sqlx::query("CREATE TRIGGER reject_report BEFORE INSERT ON session_events WHEN NEW.kind = 'assistant_message' BEGIN SELECT RAISE(ABORT, 'injected audit failure'); END")
        .execute(&pool).await.unwrap();
    let ctx = EventCtx::new("channel", "request", "agent");
    assert!(persist_report(&pool, &ctx, "report", "result", None)
        .await
        .is_err());
    assert!(repo::message::find_by_id(&pool, "report")
        .await
        .unwrap()
        .is_none());
}

async fn referenced_report(pool: &SqlitePool, child: &str, report: &str) {
    sqlx::query("UPDATE agents SET agent_kind = 'router' WHERE id = 'agent'")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT OR IGNORE INTO channel_routers (project_id,agent_id) VALUES ('project','agent')",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO conversations (id,agent_id,title,kind,project_id,parent_conversation_id,initiator_agent_id) VALUES (?,'agent','task','delegation','project','channel','agent')")
        .bind(child).execute(pool).await.unwrap();
    let source = IncomingSourceMeta {
        source_conversation_id: child.into(),
        source_conversation_title: "Task".into(),
        source_agent_name: "Worker".into(),
    };
    persist_report(
        pool,
        &EventCtx::new("channel", "request", "agent").with_sender_name(Some("Router".into())),
        report,
        "report",
        Some(&source),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn reply_reference_routes_to_actual_reported_child_and_ambiguous_references_do_not_guess() {
    let pool = pool().await;
    referenced_report(&pool, "child-a", "report-a").await;
    referenced_report(&pool, "child-b", "report-b").await;
    message(&pool, "follow-up", "user", "please continue").await;
    let reference = ContentBlock::reference("message", "report-a", "report");
    repo::message::update_content_blocks(
        &pool,
        "follow-up",
        &serde_json::to_string(&vec![reference.clone()]).unwrap(),
    )
    .await
    .unwrap();
    let conv = repo::conversation::get_by_id(&pool, "channel")
        .await
        .unwrap();
    let anchors = repo::message::list_turn_anchors(&pool, "channel")
        .await
        .unwrap();
    assert_eq!(
        followup_target(&pool, &conv, &anchors).await.unwrap(),
        FollowupTarget::Single("child-a".into())
    );
    repo::message::update_content_blocks(
        &pool,
        "follow-up",
        &serde_json::to_string(&vec![
            reference,
            ContentBlock::reference("message", "report-b", "other"),
        ])
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        followup_target(&pool, &conv, &anchors).await.unwrap(),
        FollowupTarget::Ambiguous
    );
}

#[tokio::test]
async fn plain_text_or_non_router_report_does_not_grant_a_continuation() {
    let pool = pool().await;
    referenced_report(&pool, "child", "report").await;
    message(&pool, "follow-up", "user", "continue child, report").await;
    let conv = repo::conversation::get_by_id(&pool, "channel")
        .await
        .unwrap();
    let anchors = repo::message::list_turn_anchors(&pool, "channel")
        .await
        .unwrap();
    assert_eq!(
        followup_target(&pool, &conv, &anchors).await.unwrap(),
        FollowupTarget::None
    );
    repo::message::update_content_blocks(
        &pool,
        "follow-up",
        &serde_json::to_string(&vec![ContentBlock::reference(
            "message", "report", "report",
        )])
        .unwrap(),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE agents SET agent_kind = 'standard' WHERE id = 'agent'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        followup_target(&pool, &conv, &anchors).await.unwrap(),
        FollowupTarget::None
    );
}
