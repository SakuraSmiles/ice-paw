use super::*;
use crate::infra::cancel::CancellationToken;

async fn pool() -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE conversations (id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, kind TEXT NOT NULL, project_id TEXT, parent_conversation_id TEXT, initiator_agent_id TEXT); \
         CREATE TABLE messages (id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, role TEXT NOT NULL, content TEXT NOT NULL DEFAULT 'task', content_blocks TEXT NOT NULL DEFAULT '[]', token_count INTEGER, error TEXT, created_at TEXT NOT NULL DEFAULT '2099-01-01', summary_id TEXT, model TEXT, incoming_source TEXT, sender_agent_id TEXT); \
         CREATE TABLE session_events (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT NOT NULL, seq INTEGER NOT NULL, kind TEXT NOT NULL, actor TEXT NOT NULL, turn_id TEXT, message_id TEXT, payload TEXT NOT NULL, created_at TEXT DEFAULT '2099-01-01'); \
         CREATE TABLE router_requests (id TEXT PRIMARY KEY, channel_conversation_id TEXT NOT NULL, origin_conversation_id TEXT NOT NULL, origin_agent_id TEXT NOT NULL); \
         INSERT INTO conversations VALUES ('channel', 'router', 'channel', 'p', NULL, NULL), ('child', 'expert', 'delegation', 'p', 'channel', 'router'), ('other', 'other-agent', 'chat', 'p', NULL, NULL), ('origin', 'origin-agent', 'chat', 'p', NULL, NULL);",
    ).execute(&pool).await.unwrap();
    add_message(
        &pool,
        "source",
        "channel",
        vec![ContentBlock::text("原始资料")],
    )
    .await;
    add_message(
        &pool,
        "initial",
        "child",
        vec![ContentBlock::reference("message", "source", "来源")],
    )
    .await;
    pool
}

async fn add_message(pool: &SqlitePool, id: &str, conversation: &str, blocks: Vec<ContentBlock>) {
    sqlx::query(
        "INSERT INTO messages (id, conversation_id, role, content_blocks) VALUES (?, ?, 'user', ?)",
    )
    .bind(id)
    .bind(conversation)
    .bind(serde_json::to_string(&blocks).unwrap())
    .execute(pool)
    .await
    .unwrap();
}

async fn record_user_event(pool: &SqlitePool, id: &str) {
    let row = repo::message::find_by_id(pool, id).await.unwrap().unwrap();
    let blocks: Vec<ContentBlock> = serde_json::from_str(&row.content_blocks).unwrap();
    event_log::log_user_message(
        pool,
        &EventCtx::new("child", id, "expert"),
        id,
        &row.content,
        &blocks,
        None,
    )
    .await;
}

fn ctx(pool: &SqlitePool) -> ToolContext {
    ToolContext {
        conv_id: "channel".into(),
        agent_id: "router".into(),
        project_id: Some("p".into()),
        workspace: None,
        pool: pool.clone(),
        api_key: None,
        app_handle: None,
        proposal_registry: None,
        turn_id: Some("source".into()),
        cancel: Some(CancellationToken::new()),
        tool_use_id: None,
    }
}

async fn grant(pool: &SqlitePool, initial: &str, sources: &[&str]) {
    event_log::log_router_attachment_access(
        pool,
        &EventCtx::new("child", initial, "router"),
        &RouterAttachmentAccessPayload {
            v: 1,
            parent_conversation_id: "channel".into(),
            source_message_ids: sources.iter().map(|s| s.to_string()).collect(),
            initial_message_id: initial.into(),
            execution: None,
        },
    )
    .await
    .unwrap();
    record_user_event(pool, initial).await;
}

#[tokio::test]
async fn router_attachment_transfer_requires_audited_initial_reference() {
    let pool = pool().await;
    assert!(
        ensure_attachment_access(&pool, "child", "source")
            .await
            .is_err(),
        "reference is not authority"
    );
    grant(&pool, "initial", &["source"]).await;
    ensure_attachment_access(&pool, "child", "source")
        .await
        .unwrap();
    sqlx::query("UPDATE conversations SET kind = 'worker' WHERE id = 'child'")
        .execute(&pool)
        .await
        .unwrap();
    ensure_attachment_access(&pool, "child", "source")
        .await
        .unwrap();
    ensure_attachment_access(&pool, "channel", "source")
        .await
        .unwrap();
}

#[tokio::test]
async fn router_attachment_transfer_rejects_ordinary_chat_cross_project_and_non_parent() {
    let pool = pool().await;
    grant(&pool, "initial", &["source"]).await;
    for update in [
        "UPDATE conversations SET kind = 'chat' WHERE id = 'child'",
        "UPDATE conversations SET kind = 'delegation', project_id = 'foreign' WHERE id = 'child'",
        "UPDATE conversations SET project_id = 'p', parent_conversation_id = 'other' WHERE id = 'child'",
    ] {
        sqlx::query(update).execute(&pool).await.unwrap();
        assert!(ensure_attachment_access(&pool, "child", "source").await.is_err());
    }
}

#[tokio::test]
async fn router_attachment_transfer_cannot_be_forged_by_a_later_reference() {
    let pool = pool().await;
    sqlx::query("UPDATE messages SET content_blocks = '[]' WHERE id = 'initial'")
        .execute(&pool)
        .await
        .unwrap();
    add_message(
        &pool,
        "later",
        "child",
        vec![ContentBlock::reference("message", "source", "伪造引用")],
    )
    .await;
    grant(&pool, "initial", &["source"]).await;
    record_user_event(&pool, "later").await;
    assert!(ensure_attachment_access(&pool, "child", "source")
        .await
        .is_err());
}

#[tokio::test]
async fn router_followup_can_grant_new_sources_without_changing_old_grants() {
    let pool = pool().await;
    grant(&pool, "initial", &["source"]).await;
    add_message(
        &pool,
        "new-source",
        "channel",
        vec![ContentBlock::attachment("new.pdf", "pdf", 12)],
    )
    .await;
    add_message(
        &pool,
        "followup",
        "child",
        vec![ContentBlock::reference("message", "new-source", "新资料")],
    )
    .await;
    assert!(ensure_attachment_access(&pool, "child", "new-source")
        .await
        .is_err());
    grant(&pool, "followup", &["new-source"]).await;
    ensure_attachment_access(&pool, "child", "new-source")
        .await
        .unwrap();
    ensure_attachment_access(&pool, "child", "source")
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM session_events WHERE kind = 'router_attachment_access'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        count, 2,
        "continuation appends another capability instead of changing the first"
    );
}

#[tokio::test]
async fn router_attachment_grant_must_precede_the_authorized_user_event() {
    let pool = pool().await;
    record_user_event(&pool, "initial").await;
    grant(&pool, "initial", &["source"]).await;
    assert!(
        ensure_attachment_access(&pool, "child", "source")
            .await
            .is_err(),
        "a late grant or duplicated user event cannot backdate a capability"
    );
}

#[tokio::test]
async fn router_attachment_transfer_rejects_wrong_source_creator_and_bad_fact() {
    let pool = pool().await;
    grant(&pool, "initial", &["different-source"]).await;
    assert!(ensure_attachment_access(&pool, "child", "source")
        .await
        .is_err());
    grant(&pool, "initial", &["source"]).await;
    sqlx::query("UPDATE session_events SET actor = 'agent:forged'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(ensure_attachment_access(&pool, "child", "source")
        .await
        .is_err());
    sqlx::query("UPDATE session_events SET actor = 'agent:router', payload = '{invalid'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(ensure_attachment_access(&pool, "child", "source")
        .await
        .is_err());
}

#[tokio::test]
async fn router_attachment_transfer_database_failure_never_grants_access() {
    let pool = pool().await;
    grant(&pool, "initial", &["source"]).await;
    sqlx::query("DROP TABLE session_events")
        .execute(&pool)
        .await
        .unwrap();
    assert!(ensure_attachment_access(&pool, "child", "source")
        .await
        .is_err());
}

#[tokio::test]
async fn router_child_input_copies_all_explicit_sources_and_no_private_history() {
    let pool = pool().await;
    add_message(
        &pool,
        "image",
        "channel",
        vec![
            ContentBlock::image("aW1hZ2U=", "image/png"),
            ContentBlock::attachment("report.pdf", "pdf", 42),
            ContentBlock::text("附件正文及 read_attachment_page(message_id=image)"),
        ],
    )
    .await;
    let context = ctx(&pool);
    let input = prepare(
        &context,
        true,
        "任务",
        &["source".into(), "image".into(), "source".into()],
    )
    .await
    .unwrap();
    assert_eq!(input.source_message_ids, vec!["source", "image"]);
    assert!(input
        .blocks
        .iter()
        .any(|b| matches!(b, ContentBlock::Image { data, .. } if data == "aW1hZ2U=")));
    assert!(input
        .blocks
        .iter()
        .any(|b| matches!(b, ContentBlock::Attachment { name, .. } if name == "report.pdf")));
    assert!(ContentBlock::join_text(&input.blocks).contains("附件正文"));
    let private = prepare(&context, false, "任务", &[]).await.unwrap();
    assert_eq!(private.blocks, vec![ContentBlock::text("任务")]);
    assert!(private.source_message_ids.is_empty());
    assert!(prepare(&context, false, "任务", &["source".into()])
        .await
        .is_err());
}

#[tokio::test]
async fn router_child_input_rejects_foreign_messages_and_unavailable_images() {
    let pool = pool().await;
    add_message(
        &pool,
        "foreign",
        "other",
        vec![ContentBlock::text("不能转交")],
    )
    .await;
    assert!(prepare(&ctx(&pool), true, "任务", &["foreign".into()])
        .await
        .is_err());
    sqlx::query("UPDATE messages SET content_blocks = ? WHERE id = 'source'")
        .bind(r#"[{"type":"image","data":"","media_type":"image/png"}]"#)
        .execute(&pool)
        .await
        .unwrap();
    assert!(prepare(&ctx(&pool), true, "任务", &[]).await.is_err());
}

#[tokio::test]
async fn router_attachment_access_write_failure_blocks_launch() {
    let pool = pool().await;
    let context = ctx(&pool);
    let input = prepare(&context, true, "任务", &[]).await.unwrap();
    sqlx::query("CREATE TRIGGER deny_access BEFORE INSERT ON session_events BEGIN SELECT RAISE(ABORT, 'fixture'); END")
        .execute(&pool).await.unwrap();
    assert!(input
        .record_access(
            &context,
            "child",
            "initial",
            RouterChildExecutionIdentity {
                agent_id: "expert".into(),
                model_profile_id: None,
                provider: "mock".into(),
                model: "m".into(),
                workspace_path: None,
            }
        )
        .await
        .is_err());
}

async fn register_private_request(pool: &SqlitePool, id: &str) {
    add_message(
        pool,
        id,
        "channel",
        vec![ContentBlock::text("私聊明确转交的任务")],
    )
    .await;
    sqlx::query("UPDATE messages SET incoming_source = '{\"source_conversation_id\":\"origin\"}' WHERE id = ?")
        .bind(id).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO router_requests VALUES (?, 'channel', 'origin', 'origin-agent')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn router_private_request_requires_registration_and_matching_origin() {
    let pool = pool().await;
    register_private_request(&pool, "request").await;
    assert!(valid_channel_source(&pool, "channel", "request")
        .await
        .unwrap());
    sqlx::query("UPDATE conversations SET project_id = 'another' WHERE id = 'origin'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!valid_channel_source(&pool, "channel", "request")
        .await
        .unwrap());
    sqlx::query(
        "UPDATE conversations SET project_id = 'p', agent_id = 'changed' WHERE id = 'origin'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(!valid_channel_source(&pool, "channel", "request")
        .await
        .unwrap());
    sqlx::query("DELETE FROM router_requests")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!valid_channel_source(&pool, "channel", "request")
        .await
        .unwrap());
}

#[tokio::test]
async fn router_private_request_inherits_only_its_own_approval_source() {
    let pool = pool().await;
    register_private_request(&pool, "request").await;
    let mut context = ctx(&pool);
    context.turn_id = Some("request".into());
    let input = prepare(&context, true, "任务", &[]).await.unwrap();
    assert_eq!(input.approval_source(&context).await.unwrap(), "origin");
    let mixed = prepare(&context, true, "任务", &["request".into(), "source".into()])
        .await
        .unwrap();
    assert!(
        mixed.approval_source(&context).await.is_err(),
        "a private approval cannot authorize another source"
    );
    let normal = ctx(&pool);
    assert_eq!(
        prepare(&normal, true, "任务", &[])
            .await
            .unwrap()
            .approval_source(&normal)
            .await
            .unwrap(),
        "channel"
    );
}
