use super::*;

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
    sqlx::query("INSERT INTO agents (id,name,provider,model,system_prompt,api_key_ref,temperature,max_tokens,extra_params,sort_order,cache_prompt) VALUES ('agent','test','openai','test','','',0.7,1024,'{}',0,0)")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO projects (id,name) VALUES ('project','test'),('other','other')")
        .execute(&pool)
        .await
        .unwrap();
    for (id, kind) in [("private", "chat"), ("channel", "channel")] {
        sqlx::query("INSERT INTO conversations (id,agent_id,title,kind,project_id) VALUES (?,'agent','test',?,'project')")
            .bind(id).bind(kind).execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO messages (id,conversation_id,role,content) VALUES ('turn','private','user','task')")
        .execute(&pool).await.unwrap();
    pool
}

fn request() -> RouterRequestSubmittedPayload {
    RouterRequestSubmittedPayload {
        v: 1,
        origin_conversation_id: "private".into(),
        origin_agent_id: "agent".into(),
        origin_turn_id: "turn".into(),
        origin_tool_use_id: "tool-use".into(),
        channel_conversation_id: "channel".into(),
        channel_message_id: "request".into(),
    }
}

fn source() -> IncomingSourceMeta {
    IncomingSourceMeta {
        source_conversation_id: "private".into(),
        source_conversation_title: "Private".into(),
        source_agent_name: "Agent".into(),
    }
}

#[tokio::test]
async fn private_request_and_origin_are_atomic_and_duplicate_receipt_adds_no_fact() {
    let pool = pool().await;
    assert_eq!(
        persist_request(&pool, &request(), "task", &source())
            .await
            .unwrap(),
        ("request".into(), true)
    );
    let before = repo::session_event::list_by_session(&pool, "channel", None)
        .await
        .unwrap();
    assert_eq!(before.len(), 2);
    let mut duplicate = request();
    duplicate.channel_message_id = "another-id".into();
    assert_eq!(
        persist_request(&pool, &duplicate, "task changed", &source())
            .await
            .unwrap(),
        ("request".into(), false)
    );
    let after = repo::session_event::list_by_session(&pool, "channel", None)
        .await
        .unwrap();
    assert_eq!(
        before
            .iter()
            .map(|e| (&e.kind, &e.payload, e.seq))
            .collect::<Vec<_>>(),
        after
            .iter()
            .map(|e| (&e.kind, &e.payload, e.seq))
            .collect::<Vec<_>>()
    );
    let replay: RouterRequestSubmittedPayload = serde_json::from_str(&after[1].payload).unwrap();
    assert_eq!(replay.origin_turn_id, "turn");
    assert_eq!(replay.origin_tool_use_id, "tool-use");
    assert_eq!(replay.channel_message_id, "request");
    let origin_events = repo::session_event::list_by_session(&pool, "private", None)
        .await
        .unwrap();
    assert_eq!(origin_events.len(), 1);
    assert_eq!(origin_events[0].payload, after[1].payload);
    assert_eq!(origin_events[0].turn_id.as_deref(), Some("turn"));
}

#[tokio::test]
async fn request_audit_failure_rolls_back_projection_message_without_changing_channel_mode() {
    let pool = pool().await;
    sqlx::query("CREATE TRIGGER reject_router_request BEFORE INSERT ON session_events WHEN NEW.kind = 'router_request_submitted' BEGIN SELECT RAISE(ABORT, 'injected audit failure'); END")
        .execute(&pool).await.unwrap();
    assert!(persist_request(&pool, &request(), "task", &source())
        .await
        .is_err());
    assert!(repo::message::find_by_id(&pool, "request")
        .await
        .unwrap()
        .is_none());
    assert!(origin(&pool, "request").await.unwrap().is_none());
    assert!(repo::session_event::list_by_session(&pool, "channel", None)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        repo::conversation::get_by_id(&pool, "channel")
            .await
            .unwrap()
            .router_mode,
        0
    );
}

#[tokio::test]
async fn moved_private_chat_cannot_submit_to_previous_project_channel() {
    let pool = pool().await;
    sqlx::query("UPDATE conversations SET project_id = 'other' WHERE id = 'private'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(persist_request(&pool, &request(), "task", &source())
        .await
        .is_err());
    assert!(repo::message::find_by_id(&pool, "request")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn router_report_source_uses_bound_router_id_and_name_without_model_resolution() {
    let pool = pool().await;
    persist_request(&pool, &request(), "task", &source())
        .await
        .unwrap();
    sqlx::query("INSERT INTO agents (id,name,provider,model,api_key_ref,agent_kind) VALUES ('router','项目专属 Router','mock','mock','','router')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO channel_routers (project_id,agent_id) VALUES ('project','router')")
        .execute(&pool)
        .await
        .unwrap();
    // An already-running task must still report if a model preference is now
    // unreadable. Reporting identity does not need credentials or a model call.
    sqlx::query("INSERT INTO user_preferences (key,value) VALUES ('router_model_profile_id','invalid-json')")
        .execute(&pool).await.unwrap();
    let before: Vec<(i64, String)> =
        sqlx::query_as("SELECT seq,payload FROM session_events ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let channel = repo::conversation::get_by_id(&pool, "channel")
        .await
        .unwrap();
    assert_eq!(channel.agent_id, "agent");
    let source = report_source(&pool, &channel, "agent").await.unwrap();
    assert_eq!(source.agent_id, "router");
    assert_eq!(source.agent_name, "项目专属 Router");
    assert_eq!(source.conv_id, "channel");
    assert_eq!(source.project_id.as_deref(), Some("project"));
    let after: Vec<(i64, String)> =
        sqlx::query_as("SELECT seq,payload FROM session_events ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        before, after,
        "correct future attribution never rewrites old facts"
    );
}

#[tokio::test]
async fn router_report_source_creates_missing_router_once_using_origin_model() {
    let pool = pool().await;
    sqlx::query("INSERT INTO model_profiles (id,alias,provider,model,api_key_ref) VALUES ('origin-profile','origin','mock','mock','')")
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE agents SET model_profile_id = 'origin-profile' WHERE id = 'agent'")
        .execute(&pool)
        .await
        .unwrap();
    let channel = repo::conversation::get_by_id(&pool, "channel")
        .await
        .unwrap();
    let first = report_source(&pool, &channel, "agent").await.unwrap();
    let second = report_source(&pool, &channel, "agent").await.unwrap();
    assert_eq!(first.agent_id, second.agent_id);
    assert_ne!(first.agent_id, channel.agent_id);
    let router = repo::agent::get_by_id(&pool, &first.agent_id)
        .await
        .unwrap();
    assert_eq!(router.agent_kind, "router");
    assert_eq!(first.agent_name, router.name);
    assert_eq!(router.model_profile_id.as_deref(), Some("origin-profile"));
    assert_eq!(
        repo::conversation::get_by_id(&pool, "channel")
            .await
            .unwrap()
            .agent_id,
        "agent"
    );
}

#[tokio::test]
async fn router_report_source_rejects_member_binding_instead_of_impersonating_router() {
    let pool = pool().await;
    sqlx::query("INSERT INTO channel_routers (project_id,agent_id) VALUES ('project','agent')")
        .execute(&pool)
        .await
        .unwrap();
    let channel = repo::conversation::get_by_id(&pool, "channel")
        .await
        .unwrap();
    assert!(report_source(&pool, &channel, "agent").await.is_err());
    assert!(repo::session_event::list_by_session(&pool, "private", None)
        .await
        .unwrap()
        .is_empty());
}
