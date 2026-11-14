use super::*;

async fn pool(cap: u64) -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE session_events (session_id TEXT, kind TEXT, seq INTEGER, turn_id TEXT, payload TEXT)")
        .execute(&pool).await.unwrap();
    let initial = serde_json::json!({
        "v":1,"provider":"mock","effective_model":"m","tools_enabled":true,"tool_names":[],"budget_max_tokens":cap,
    });
    sqlx::query("INSERT INTO session_events VALUES ('child','turn_context',1,'first',?)")
        .bind(initial.to_string())
        .execute(&pool)
        .await
        .unwrap();
    pool
}

async fn ended(pool: &SqlitePool, seq: i32, turn: &str, rounds: u32, usage: serde_json::Value) {
    let payload = serde_json::json!({"v":1,"termination":"error","rounds":rounds,"usage":usage});
    sqlx::query("INSERT INTO session_events VALUES ('child','turn_ended',?,?,?)")
        .bind(seq)
        .bind(turn)
        .bind(payload.to_string())
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn router_resume_budget_subtracts_all_turns_without_reopening_the_cap() {
    let pool = pool(1000).await;
    ended(
        &pool,
        2,
        "first",
        1,
        serde_json::json!({"prompt_tokens":100,"cached_tokens":20,"completion_tokens":100}),
    )
    .await;
    assert_eq!(remaining_budget(&pool, "child").await.unwrap(), 818);
    ended(
        &pool,
        4,
        "retry",
        1,
        serde_json::json!({"prompt_tokens":300,"completion_tokens":20}),
    )
    .await;
    assert_eq!(remaining_budget(&pool, "child").await.unwrap(), 498);
    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    remaining_budget(&pool, "child").await.unwrap();
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        before, after,
        "budget accounting only reads the append-only history"
    );
}

#[tokio::test]
async fn router_resume_budget_uses_latest_fact_per_turn_and_first_budget() {
    let pool = pool(1000).await;
    ended(
        &pool,
        2,
        "first",
        1,
        serde_json::json!({"prompt_tokens":100,"completion_tokens":0}),
    )
    .await;
    ended(
        &pool,
        3,
        "first",
        2,
        serde_json::json!({"prompt_tokens":300,"completion_tokens":0}),
    )
    .await;
    sqlx::query("INSERT INTO session_events VALUES ('child','turn_context',4,'retry',?)")
        .bind(serde_json::json!({"v":1,"provider":"mock","effective_model":"m","tools_enabled":true,"tool_names":[],"budget_max_tokens":700}).to_string())
        .execute(&pool).await.unwrap();
    ended(
        &pool,
        5,
        "retry",
        1,
        serde_json::json!({"prompt_tokens":200,"completion_tokens":0}),
    )
    .await;
    assert_eq!(remaining_budget(&pool, "child").await.unwrap(), 500);
}

#[tokio::test]
async fn router_resume_unknown_usage_never_resets_the_budget() {
    let pool = pool(1000).await;
    assert!(
        remaining_budget(&pool, "child").await.is_err(),
        "no terminal evidence"
    );
    ended(&pool, 2, "first", 1, serde_json::Value::Null).await;
    assert!(
        remaining_budget(&pool, "child").await.is_err(),
        "a consumed round without usage is unknown"
    );
    ended(
        &pool,
        3,
        "first",
        1,
        serde_json::json!({"prompt_tokens":1500,"completion_tokens":0}),
    )
    .await;
    assert!(
        remaining_budget(&pool, "child").await.is_err(),
        "exhausted budget cannot become a new allowance"
    );
}

#[tokio::test]
async fn router_resume_zero_round_setup_failure_can_retry_but_corruption_cannot() {
    let pool = pool(1000).await;
    ended(&pool, 2, "first", 0, serde_json::Value::Null).await;
    assert_eq!(remaining_budget(&pool, "child").await.unwrap(), 1000);
    sqlx::query("INSERT INTO session_events VALUES ('child','turn_ended',3,'broken','{broken')")
        .execute(&pool)
        .await
        .unwrap();
    assert!(remaining_budget(&pool, "child").await.is_err());
}

fn identity() -> RouterChildExecutionIdentity {
    RouterChildExecutionIdentity {
        agent_id: "member".into(),
        model_profile_id: Some("profile".into()),
        provider: "mock".into(),
        model: "m".into(),
        workspace_path: Some("workspace".into()),
    }
}

async fn identity_fact(pool: &SqlitePool, seq: i32, identity: RouterChildExecutionIdentity) {
    let payload = RouterAttachmentAccessPayload {
        v: 1,
        parent_conversation_id: "channel".into(),
        source_message_ids: vec!["source".into()],
        initial_message_id: "first".into(),
        execution: Some(identity),
    };
    sqlx::query(
        "INSERT INTO session_events VALUES ('child','router_attachment_access',?,'first',?)",
    )
    .bind(seq)
    .bind(serde_json::to_string(&payload).unwrap())
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn router_resume_keeps_original_actor_profile_model_and_workspace() {
    let pool = pool(1000).await;
    let original = identity();
    identity_fact(&pool, 0, identity()).await;
    verify_execution_identity(&pool, "child", &original)
        .await
        .unwrap();

    for field in ["agent", "profile", "provider", "model", "workspace"] {
        let mut changed = identity();
        match field {
            "agent" => changed.agent_id = "other".into(),
            "profile" => changed.model_profile_id = Some("replacement".into()),
            "provider" => changed.provider = "other".into(),
            "model" => changed.model = "new-model".into(),
            "workspace" => changed.workspace_path = Some("new-workspace".into()),
            _ => unreachable!(),
        }
        assert!(
            verify_execution_identity(&pool, "child", &changed)
                .await
                .is_err(),
            "{field}"
        );
    }
    // Credentials are deliberately absent from the identity. Rotating a key
    // leaves this exact check unchanged and never writes the key to an event.
    let encoded = serde_json::to_value(&original).unwrap();
    assert!(encoded.get("api_key").is_none());
}

#[tokio::test]
async fn router_resume_identity_requires_first_launch_and_matching_actual_context() {
    let first_pool = pool(1000).await;
    assert!(verify_execution_identity(&first_pool, "child", &identity())
        .await
        .is_err());
    let mut original = identity();
    original.model = "old-model".into();
    identity_fact(&first_pool, 0, original).await;
    identity_fact(&first_pool, 3, identity()).await;
    assert!(
        verify_execution_identity(&first_pool, "child", &identity())
            .await
            .is_err(),
        "a later capability fact cannot replace the original model identity"
    );

    let pool = pool(1000).await;
    let mut incorrect_actual_model = identity();
    incorrect_actual_model.model = "other".into();
    identity_fact(&pool, 0, incorrect_actual_model).await;
    let mut current = identity();
    current.model = "other".into();
    assert!(
        verify_execution_identity(&pool, "child", &current)
            .await
            .is_err(),
        "identity alone is insufficient when first turn_context records a different model"
    );
}
