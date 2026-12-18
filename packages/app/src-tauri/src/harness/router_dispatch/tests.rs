use super::*;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};

use crate::commands::agent_cmd::MockAgentCmd;
use crate::infra::protocol::ToolDef;
use async_trait::async_trait;

pub(super) struct FakeProvider {
    deltas: Vec<ChatDelta>,
    pub(super) calls: AtomicUsize,
    hang: bool,
    token: Mutex<Option<CancellationToken>>,
    error: Option<&'static str>,
    stream_error: Option<&'static str>,
}

impl FakeProvider {
    pub(super) fn output(text: &str) -> Self {
        Self {
            deltas: vec![
                ChatDelta::Delta {
                    content: text.into(),
                },
                ChatDelta::Done {
                    finish_reason: Some("stop".into()),
                },
            ],
            calls: AtomicUsize::new(0),
            hang: false,
            token: Mutex::new(None),
            error: None,
            stream_error: None,
        }
    }
}

#[async_trait]
impl LlmProvider for FakeProvider {
    async fn stream_chat(
        &self,
        _key: &str,
        messages: Vec<ChatMessage>,
        tools: Option<Vec<ToolDef>>,
        temperature: f64,
        max_tokens: i32,
        _model: Option<&str>,
        cancel: CancellationToken,
    ) -> AppResult<Pin<Box<dyn futures::Stream<Item = AppResult<ChatDelta>> + Send>>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.token.lock().unwrap() = Some(cancel);
        assert!(tools.is_none(), "Router has no executable tools");
        assert_eq!(temperature, 0.0);
        assert_eq!(max_tokens, OUTPUT_TOKEN_LIMIT);
        assert!(!messages.is_empty());
        if let Some(error) = self.error {
            return Err(AppError::Llm(error.into()));
        }
        if self.hang {
            return Ok(Box::pin(futures::stream::pending()));
        }
        let mut result: Vec<AppResult<ChatDelta>> =
            self.deltas.clone().into_iter().map(Ok).collect();
        if let Some(error) = self.stream_error {
            result.push(Err(AppError::Stream(error.into())));
        }
        Ok(Box::pin(futures::stream::iter(result)))
    }
    fn model_name(&self) -> &str {
        "fake-router"
    }
}

struct FakeResolver {
    calls: Mutex<Vec<String>>,
    provider: std::sync::Arc<FakeProvider>,
}

#[async_trait]
impl FallbackResolver for FakeResolver {
    async fn resolve(
        &self,
        id: &str,
        cap: i32,
        _cache: bool,
    ) -> AppResult<super::super::r#loop::fallback::ResolvedModel> {
        self.calls.lock().unwrap().push(id.into());
        assert_eq!(cap, OUTPUT_TOKEN_LIMIT);
        Ok(super::super::r#loop::fallback::ResolvedModel {
            profile_id: id.into(),
            alias: id.into(),
            provider: self.provider.clone(),
            api_key: "test-only".into(),
            model: "fake".into(),
            max_tokens: cap,
            // Router 决策是纯文本调用，不涉及图片
            eff_vision: false,
        })
    }
}

#[tokio::test]
async fn fallback_uses_only_configured_chain_and_obeys_attempt_cap() {
    let (pool, _, router) = fixture().await;
    let mut agent = repo::agent::get_by_id(&pool, &router).await.unwrap();
    agent.fallback_profile_ids = Some(r#"["profile","backup","backup","third","fourth"]"#.into());
    let mut primary = FakeProvider::output("");
    primary.error = Some("429 rate limit exceeded");
    let backup = std::sync::Arc::new(FakeProvider::output("ok"));
    let resolver = FakeResolver {
        calls: Mutex::new(Vec::new()),
        provider: backup.clone(),
    };
    let result = call_with_fallback(
        &primary,
        "test",
        &agent,
        vec![ChatMessage::from_text("user", "task")],
        &CancellationToken::new(),
        Some(&resolver),
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.0, "ok");
    assert_eq!(*resolver.calls.lock().unwrap(), vec!["backup"]);
    let mut failed_backup = FakeProvider::output("");
    failed_backup.error = Some("429 rate limit exceeded");
    let resolver = FakeResolver {
        calls: Mutex::new(Vec::new()),
        provider: std::sync::Arc::new(failed_backup),
    };
    assert!(call_with_fallback(
        &primary,
        "test",
        &agent,
        vec![ChatMessage::from_text("user", "task")],
        &CancellationToken::new(),
        Some(&resolver),
        None
    )
    .await
    .is_err());
    assert_eq!(*resolver.calls.lock().unwrap(), vec!["backup", "third"]);
    primary.error = Some("401 invalid api key");
    let resolver = FakeResolver {
        calls: Mutex::new(Vec::new()),
        provider: backup,
    };
    assert!(call_with_fallback(
        &primary,
        "test",
        &agent,
        vec![ChatMessage::from_text("user", "task")],
        &CancellationToken::new(),
        Some(&resolver),
        None
    )
    .await
    .is_err());
    assert!(
        resolver.calls.lock().unwrap().is_empty(),
        "auth failure never silently changes model"
    );
}

#[tokio::test]
async fn model_audit_keeps_failed_attempt_usage_and_original_inputs_without_credentials() {
    let (pool, _, router) = fixture().await;
    sqlx::query("INSERT INTO model_profiles (id,alias,provider,model,api_key_ref) VALUES ('backup','backup','mock','fake','slot')").execute(&pool).await.unwrap();
    let mut agent = repo::agent::get_by_id(&pool, &router).await.unwrap();
    agent.fallback_profile_ids = Some(r#"["backup"]"#.into());
    let mut primary = FakeProvider::output("partial");
    primary.deltas.pop();
    primary.deltas.push(ChatDelta::Usage {
        usage: TokenUsage {
            prompt_tokens: 10,
            completion_tokens: 3,
            cached_tokens: 0,
        },
    });
    primary.stream_error = Some("429 rate limit exceeded api_key=secret-provider-key");
    let mut backup = FakeProvider::output("ok");
    backup.deltas.insert(
        1,
        ChatDelta::Usage {
            usage: TokenUsage {
                prompt_tokens: 20,
                completion_tokens: 5,
                cached_tokens: 4,
            },
        },
    );
    let resolver = FakeResolver {
        calls: Mutex::new(Vec::new()),
        provider: std::sync::Arc::new(backup),
    };
    let mut audit = new_audit("source", "trigger", "message");
    audit.router_agent_id = Some(router.clone());
    let system = ensure_system_conversation(&pool, "p", &router)
        .await
        .unwrap();
    audit.router_conversation_id = Some(system.clone());
    call_with_fallback(
        &primary,
        "secret-provider-key",
        &agent,
        vec![ChatMessage::from_text("user", "原始输入")],
        &CancellationToken::new(),
        Some(&resolver),
        Some(ModelAuditSink {
            pool: &pool,
            audit: &mut audit,
        }),
    )
    .await
    .unwrap();
    assert_eq!(audit.usage.as_ref().unwrap().prompt_tokens, 30);
    assert_eq!(audit.usage.as_ref().unwrap().completion_tokens, 8);
    assert_eq!(audit.model_attempts.len(), 2);
    assert_eq!(audit.model_attempts[0].status, "failed");
    assert_eq!(audit.model_profile_id.as_deref(), Some("backup"));
    let rows: Vec<String> = sqlx::query_scalar("SELECT payload FROM session_events WHERE session_id = ? AND kind = 'router_model_call' ORDER BY seq").bind(&system).fetch_all(&pool).await.unwrap();
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|raw| !raw.contains("secret-provider-key")));
    let failed: event_log::RouterModelCallPayload = serde_json::from_str(&rows[1]).unwrap();
    assert_eq!(failed.output.as_deref(), Some("partial"));
    assert_eq!(failed.usage.unwrap().completion_tokens, 3);
    assert_eq!(failed.messages[0].content_text(), "原始输入");
}

#[tokio::test]
async fn workflow_checkpoint_appends_only_allowed_engine_states_and_keeps_origin() {
    let (pool, cmd, _) = fixture().await;
    let provider = FakeProvider::output(
        r#"{"action":"assign","reason":"适合","assignments":[{"agent_id":"b","task":"检查"}]}"#,
    );
    let decision = decide_with_provider(
        &pool,
        &cmd,
        input("检查"),
        &CancellationToken::new(),
        Some(&provider),
    )
    .await
    .unwrap();
    assert!(
        record_checkpoint(&pool, &decision, "dispatched", "无效检查点", vec![])
            .await
            .is_err()
    );
    assert!(record_checkpoint(
        &pool,
        &decision,
        "blocked",
        "不存在的任务",
        vec![DispatchTarget {
            agent_id: "b".into(),
            child_conversation_id: "missing".into()
        }]
    )
    .await
    .is_err());
    record_checkpoint(
        &pool,
        &decision,
        "blocked",
        "达到自动推进批次数，请查看产物后继续。",
        vec![],
    )
    .await
    .unwrap();
    let facts = audit(&pool, "source").await;
    assert_eq!(facts.len(), 2);
    assert_eq!(facts[0].phase, "planned");
    assert_eq!(facts[1].phase, "blocked");
    assert_eq!(facts[1].action, "workflow");
    assert_eq!(facts[1].decision_id, decision.decision_id);
    assert_eq!(facts[1].trigger.reference_id, "trigger");
}

#[tokio::test]
async fn explicit_followup_preserves_child_and_audits_without_model() {
    let (pool, _, router) = fixture().await;
    sqlx::query("INSERT INTO conversations (id,agent_id,project_id,parent_conversation_id,initiator_agent_id,kind) VALUES ('child','b','p','source',?,'delegation')")
        .bind(&router).execute(&pool).await.unwrap();
    repo::preferences::set(
        &pool,
        super::super::router_config::GLOBAL_PROFILE_KEY,
        r#""missing-profile""#,
    )
    .await
    .unwrap();
    let decision = decide_followup(&pool, input("补充最后一段"), "child")
        .await
        .unwrap();
    assert!(
        matches!(&decision.action, RouterAction::Continue { child_conversation_id, task } if child_conversation_id == "child" && task == "补充最后一段")
    );
    let facts = audit(&pool, "source").await;
    assert_eq!(facts[0].action, "continue");
    assert_eq!(facts[0].trigger.kind, "followup");
    assert!(facts[0].model_attempts.is_empty());
    assert_eq!(
        facts[0].validated_plan.as_ref().unwrap()["child_conversation_id"],
        "child"
    );
    let calls: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM session_events WHERE kind = 'router_model_call'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(calls, 0);
    sqlx::query("UPDATE conversations SET initiator_agent_id = 'a' WHERE id = 'child'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(decide_followup(&pool, input("补充"), "child")
        .await
        .is_err());
    sqlx::query("UPDATE conversations SET initiator_agent_id = ?, parent_conversation_id = NULL WHERE id = 'child'").bind(router).execute(&pool).await.unwrap();
    assert!(decide_followup(&pool, input("补充"), "child")
        .await
        .is_err());
}

#[tokio::test]
async fn engine_redirect_is_strictly_audited_and_invalid_source_cannot_get_decision() {
    let (pool, _, _) = fixture().await;
    repo::preferences::set(
        &pool,
        super::super::router_config::GLOBAL_PROFILE_KEY,
        r#""missing-profile""#,
    )
    .await
    .unwrap();
    let decision = reject_request(
        &pool,
        input("同时修改两项"),
        "引用了多个任务，请分开发送。未创建新任务。",
    )
    .await
    .unwrap();
    assert!(matches!(decision.action, RouterAction::Redirect { .. }));
    let facts = audit(&pool, "source").await;
    assert_eq!(facts[0].phase, "completed");
    assert!(facts[0].model_attempts.is_empty());
    sqlx::query("CREATE TRIGGER fail_redirect BEFORE INSERT ON session_events WHEN NEW.kind='router_decision' BEGIN SELECT RAISE(ABORT,'audit unavailable'); END").execute(&pool).await.unwrap();
    assert!(reject_request(&pool, input("无法分流"), "请分开发送。")
        .await
        .is_err());
    let mut request = input("无法分流");
    request.trigger_id = "invented";
    assert!(reject_request(&pool, request, "请分开发送。")
        .await
        .is_err());
}

#[tokio::test]
async fn direct_zero_model_route_still_rejects_archived_project_or_forged_router_identity() {
    let (pool, _, router) = fixture().await;
    sqlx::query("UPDATE projects SET archived = 1 WHERE id = 'p'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(reject_request(&pool, input("修改报告"), "请分开发送")
        .await
        .is_err());
    sqlx::query("UPDATE projects SET archived = 0 WHERE id = 'p'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE agents SET agent_kind = 'standard' WHERE id = ?")
        .bind(router)
        .execute(&pool)
        .await
        .unwrap();
    assert!(reject_request(&pool, input("修改报告"), "请分开发送")
        .await
        .is_err());
}

#[tokio::test]
async fn source_kind_and_real_user_trigger_are_checked_before_model() {
    let (pool, cmd, _) = fixture().await;
    let provider = FakeProvider::output("must not run");
    let mut request = input("检查");
    request.trigger_id = "fabricated";
    assert!(decide_with_provider(
        &pool,
        &cmd,
        request,
        &CancellationToken::new(),
        Some(&provider)
    )
    .await
    .is_err());
    sqlx::query("UPDATE conversations SET router_mode = 1, kind = 'chat' WHERE id = 'source'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(decide_with_provider(
        &pool,
        &cmd,
        input("检查"),
        &CancellationToken::new(),
        Some(&provider)
    )
    .await
    .is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert!(cmd.call_log().is_empty());
}

#[tokio::test]
async fn retired_mode_bit_cannot_disable_router_or_reactivate_election() {
    let (pool, cmd, _) = fixture().await;
    sqlx::query("UPDATE conversations SET router_mode = 0 WHERE id = 'source'")
        .execute(&pool)
        .await
        .unwrap();
    let provider = FakeProvider::output(
        r#"{"action":"redirect","reason":"需要明确范围","message":"请补充任务目标"}"#,
    );
    let result = decide_with_provider(
        &pool,
        &cmd,
        input("检查"),
        &CancellationToken::new(),
        Some(&provider),
    )
    .await
    .unwrap();
    assert!(matches!(result.action, RouterAction::Redirect { .. }));
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let elections: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_events WHERE kind IN ('channel_election','channel_coordinator')")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(elections, 0);
}

pub(super) async fn fixture() -> (SqlitePool, MockAgentCmd, String) {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!("./src/db/migrations")
        .run(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO projects (id, name) VALUES ('p', 'test')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO model_profiles (id, alias, provider, model, api_key_ref) VALUES ('profile', 'test', 'mock', 'model', 'slot')")
        .execute(&pool).await.unwrap();
    for (id, kind) in [
        ("a", "standard"),
        ("b", "standard"),
        ("hidden", "ephemeral"),
    ] {
        sqlx::query("INSERT INTO agents (id, name, provider, model, api_key_ref, model_profile_id, agent_kind) VALUES (?, ?, 'mock', 'm', 'slot', 'profile', ?)")
            .bind(id).bind(id).bind(kind).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO project_agents (project_id, agent_id) VALUES ('p', ?)")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO conversations (id, agent_id, project_id, kind, router_mode) VALUES ('source', 'a', 'p', 'channel', 1)")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO messages (id, conversation_id, role, content) VALUES ('trigger', 'source', 'user', 'test')")
        .execute(&pool).await.unwrap();
    let router = crate::commands::channel_cmd::ensure_project_router(&pool, "p")
        .await
        .unwrap();
    let cmd = MockAgentCmd::new();
    cmd.seed(
        repo::agent::get_by_id(&pool, &router).await.unwrap(),
        "secret-provider-key".into(),
        None,
    );
    (pool, cmd, router)
}

fn input(text: &str) -> RouterInput<'_> {
    RouterInput {
        project_id: "p",
        source_conversation_id: "source",
        trigger_id: "trigger",
        trigger_kind: "message",
        text,
        exclude_agent_id: Some("a"),
        preferred_agent_id: None,
        max_assignments: 3,
    }
}

pub(super) async fn audit(pool: &SqlitePool, conversation: &str) -> Vec<RouterDecisionPayload> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT payload FROM session_events WHERE session_id = ? AND kind = 'router_decision' ORDER BY seq")
        .bind(conversation).fetch_all(pool).await.unwrap();
    rows.into_iter()
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .collect()
}

#[tokio::test]
async fn greeting_uses_no_model_or_credentials_and_reuses_system_host() {
    let (pool, _, router) = fixture().await;
    let empty_cmd = MockAgentCmd::new();
    let provider = FakeProvider::output("this must not run");
    let cancel = CancellationToken::new();
    let first = decide(&pool, &empty_cmd, input("你好！"), &cancel)
        .await
        .unwrap();
    let second = decide_with_provider(&pool, &empty_cmd, input("谢谢。"), &cancel, Some(&provider))
        .await
        .unwrap();
    assert!(matches!(first.action, RouterAction::Greeting { .. }));
    assert_eq!(first.router_agent_id, router);
    assert_eq!(first.router_conversation_id, second.router_conversation_id);
    assert!(empty_cmd.call_log().is_empty());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let events = audit(&pool, "source").await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].phase, "completed");
    assert_eq!(events[0].action, "gate");
    assert!(events[0].usage.is_none());
    let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(messages, 1, "Gate does not fabricate an assistant answer");
    assert!(greeting("你好，请删除旧文件").is_none());
}

#[tokio::test]
async fn plan_is_audited_before_dispatch_and_actual_children_are_separate() {
    let (pool, cmd, _) = fixture().await;
    let mut provider = FakeProvider::output(
        r#"{"action":"assign","reason":"成员适合","assignments":[{"agent_id":"b","task":"检查报告"}]}"#,
    );
    provider.deltas.insert(
        1,
        ChatDelta::Usage {
            usage: TokenUsage {
                prompt_tokens: 80,
                completion_tokens: 20,
                cached_tokens: 40,
            },
        },
    );
    let decision = decide_with_provider(
        &pool,
        &cmd,
        input("检查报告"),
        &CancellationToken::new(),
        Some(&provider),
    )
    .await
    .unwrap();
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert!(
        matches!(&decision.action, RouterAction::Assign { assignments } if assignments[0].agent_id == "b")
    );
    let events = audit(&pool, "source").await;
    assert_eq!(events[0].phase, "planned");
    assert!(events[0].targets.is_empty());
    assert_eq!(
        events[0]
            .candidates
            .iter()
            .map(|c| c.agent_id.as_str())
            .collect::<Vec<_>>(),
        vec!["b"]
    );
    assert_eq!(events[0].usage.as_ref().unwrap().completion_tokens, 20);
    assert_eq!(
        audit(&pool, &decision.router_conversation_id).await.len(),
        1
    );
    assert!(record_dispatch(
        &pool,
        &decision,
        vec![DispatchTarget {
            agent_id: "b".into(),
            child_conversation_id: "nonexistent".into()
        }]
    )
    .await
    .is_err());
    sqlx::query("INSERT INTO conversations (id, agent_id, project_id, kind, parent_conversation_id) VALUES ('child', 'b', 'p', 'delegation', 'source')")
        .execute(&pool).await.unwrap();
    record_dispatch(
        &pool,
        &decision,
        vec![DispatchTarget {
            agent_id: "b".into(),
            child_conversation_id: "child".into(),
        }],
    )
    .await
    .unwrap();
    record_failure(
        &pool,
        &decision,
        &AppError::Validation("another child refused".into()),
    )
    .await
    .unwrap();
    let events = audit(&pool, "source").await;
    assert_eq!(events.len(), 3);
    assert_eq!(events[1].phase, "dispatched");
    assert_eq!(events[2].phase, "failed");
    assert_eq!(
        events[2].targets[0].child_conversation_id, "child",
        "partial success survives later failure"
    );
}

#[tokio::test]
async fn authorization_failure_appends_accurate_safe_reason_without_rewriting_plan() {
    let (pool, cmd, _) = fixture().await;
    let provider = FakeProvider::output(
        r#"{"action":"assign","reason":"成员适合","assignments":[{"agent_id":"b","task":"检查报告"}]}"#,
    );
    let decision = decide_with_provider(
        &pool,
        &cmd,
        input("检查报告"),
        &CancellationToken::new(),
        Some(&provider),
    )
    .await
    .unwrap();
    let original = repo::session_event::list_by_session(&pool, "source", None)
        .await
        .unwrap();
    record_failure(
        &pool,
        &decision,
        &AppError::AuthorizationRequired {
            tool: "start_delegate secret-tool-value".into(),
            reason: "用户拒绝，api_key=sk-test-must-not-leak".into(),
        },
    )
    .await
    .unwrap();
    for conversation in ["source", decision.router_conversation_id.as_str()] {
        let records = audit(&pool, conversation).await;
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].phase, "planned");
        assert_eq!(records[1].phase, "failed");
        let reason = &records[1].reason;
        assert!(reason.contains("尚未获得执行许可"));
        assert!(reason.contains("重试") && reason.contains("授权提示"));
        assert!(!reason.contains("无法读取配置") && !reason.contains("保存调度记录"));
        assert!(!reason.contains("sk-test") && !reason.contains("secret-tool-value"));
    }
    let after = repo::session_event::list_by_session(&pool, "source", None)
        .await
        .unwrap();
    assert_eq!(after[0].payload, original[0].payload);
    assert_eq!(after[0].seq, original[0].seq);
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "a refusal does not retry the model"
    );
}

#[test]
fn rejects_unknown_duplicate_or_excessive_targets_and_invalid_worker() {
    let candidates = vec![RouterCandidate {
        agent_id: "a".into(),
        name: "a".into(),
    }];
    let profiles = vec![("profile".into(), "test".into())];
    for raw in [
        r#"{"action":"assign","reason":"x","assignments":[{"agent_id":"foreign","task":"x"}]}"#,
        r#"{"action":"assign","reason":"x","assignments":[]}"#,
        r#"{"action":"assign","reason":"x","assignments":[{"agent_id":"a","task":"x"},{"agent_id":"a","task":"y"}]}"#,
        r#"{"action":"assign","reason":"x","assignments":[{"agent_id":"a","task":""}]}"#,
        r#"{"action":"run_command","reason":"x","command":"bad"}"#,
        r#"{"action":"redirect","reason":"x","message":"clarify","api_key":"secret"}"#,
        r#"{"action":"spawn","reason":"x","spec":{"purpose":"x","role_prompt":"x","model_profile_id":"foreign","task":"x"}}"#,
        r#"{"action":"spawn","reason":"x","spec":{"purpose":"x","role_prompt":"x","model_profile_id":"profile","task":"x","max_total_tokens":-1}}"#,
        r#"{"action":"spawn","reason":"x","spec":{"purpose":"x","role_prompt":"x","model_profile_id":"profile","task":"x","api_key":"secret"}}"#,
    ] {
        assert!(
            parse_decision(raw, &candidates, &profiles, 1).is_err(),
            "accepted invalid plan: {raw}"
        );
    }
    let (action, _) = parse_decision(r#"{"action":"spawn","reason":"no matching member","spec":{"purpose":"x","role_prompt":"x","model_profile_id":"profile","task":"x"}}"#, &candidates, &profiles, 1).unwrap();
    assert!(
        matches!(action, RouterAction::Worker { spec } if spec.max_total_tokens == Some(100_000))
    );
}

#[tokio::test]
async fn invalid_response_audits_safe_failure_without_model_text_or_fallback() {
    let (pool, cmd, _) = fixture().await;
    let provider = FakeProvider::output("sensitive raw answer secret-provider-key");
    let error = decide_with_provider(
        &pool,
        &cmd,
        input("检查报告"),
        &CancellationToken::new(),
        Some(&provider),
    )
    .await
    .unwrap_err();
    assert!(!error.to_string().contains("secret-provider-key"));
    let events = audit(&pool, "source").await;
    assert_eq!(events[0].phase, "failed");
    assert_eq!(events[0].action, "error");
    assert!(events[0].targets.is_empty());
    let raw = serde_json::to_string(&events[0]).unwrap();
    assert!(!raw.contains("sensitive raw answer"));
    let children: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM conversations WHERE parent_conversation_id = 'source'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(children, 0);
}

#[tokio::test]
async fn zero_tool_stream_rejects_tool_calls_truncation_missing_done_and_output_bloat() {
    let cases = vec![
        vec![ChatDelta::ToolCallStart {
            id: "x".into(),
            name: "write_file".into(),
        }],
        vec![ChatDelta::Delta {
            content: "{}".into(),
        }],
        vec![ChatDelta::Done {
            finish_reason: Some("length".into()),
        }],
        vec![ChatDelta::Thinking {
            content: "x".repeat(OUTPUT_BYTE_LIMIT + 1),
        }],
    ];
    for deltas in cases {
        let mut provider = FakeProvider::output("");
        provider.deltas = deltas;
        assert!(call_model(
            &provider,
            "key",
            vec![ChatMessage::from_text("user", "x")],
            &CancellationToken::new(),
            DECISION_TIMEOUT
        )
        .await
        .is_err());
        assert!(provider
            .token
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_cancelled());
    }
}

#[tokio::test]
async fn timeout_and_user_cancellation_interrupt_a_silent_stream() {
    let mut provider = FakeProvider::output("");
    provider.hang = true;
    let cancel = CancellationToken::new();
    let timed = call_model(
        &provider,
        "key",
        vec![ChatMessage::from_text("user", "x")],
        &cancel,
        Duration::from_millis(10),
    )
    .await;
    assert!(timed.unwrap_err().to_string().contains("超时"));
    assert!(
        !cancel.is_cancelled(),
        "timeout only cancels this model call"
    );
    assert!(provider
        .token
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .is_cancelled());
    let cancel_work = async {
        while provider.calls.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(
        call_model(
            &provider,
            "key",
            vec![ChatMessage::from_text("user", "x")],
            &cancel,
            DECISION_TIMEOUT
        ),
        cancel_work,
    );
    assert!(matches!(result, Err(AppError::Cancelled)));
}

#[tokio::test]
async fn audit_write_failure_never_returns_an_executable_plan() {
    let (pool, cmd, _) = fixture().await;
    sqlx::query("CREATE TRIGGER fail_router_audit BEFORE INSERT ON session_events WHEN NEW.kind = 'router_decision' BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END")
        .execute(&pool).await.unwrap();
    let provider = FakeProvider::output(
        r#"{"action":"assign","reason":"x","assignments":[{"agent_id":"b","task":"x"}]}"#,
    );
    assert!(decide_with_provider(
        &pool,
        &cmd,
        input("任务"),
        &CancellationToken::new(),
        Some(&provider)
    )
    .await
    .is_err());
    assert!(audit(&pool, "source").await.is_empty());
}

#[tokio::test]
async fn concurrent_router_creation_is_atomic_and_bind_failure_rolls_back() {
    let (pool, _, _) = fixture().await;
    sqlx::query("INSERT INTO projects (id, name) VALUES ('second', 'test')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO project_agents (project_id, agent_id) VALUES ('second', 'a')")
        .execute(&pool)
        .await
        .unwrap();
    let (one, two) = tokio::join!(
        crate::commands::channel_cmd::ensure_project_router(&pool, "second"),
        crate::commands::channel_cmd::ensure_project_router(&pool, "second"),
    );
    assert_eq!(one.unwrap(), two.unwrap());
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE agent_kind = 'router'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        count, 2,
        "one Router per project, no orphan from losing creator"
    );
    sqlx::query("INSERT INTO projects (id, name) VALUES ('third', 'test')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO project_agents (project_id, agent_id) VALUES ('third', 'a')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER fail_router_bind BEFORE INSERT ON channel_routers WHEN NEW.project_id = 'third' BEGIN SELECT RAISE(ABORT, 'bind unavailable'); END")
        .execute(&pool).await.unwrap();
    assert!(
        crate::commands::channel_cmd::ensure_project_router(&pool, "third")
            .await
            .is_err()
    );
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agents WHERE agent_kind = 'router'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(after, count);
}

#[tokio::test]
async fn router_report_replay_keeps_source_and_sender_without_model_usage() {
    let (pool, _, router) = fixture().await;
    let ctx =
        EventCtx::new("source", "trigger", &router).with_sender_name(Some("项目 Router".into()));
    let source = event_log::IncomingSourceMeta {
        source_conversation_id: "child".into(),
        source_conversation_title: "检查报告".into(),
        source_agent_name: "b".into(),
    };
    let blocks = vec![crate::infra::protocol::ContentBlock::text(
        "【异步委派完成】检查完成",
    )];
    event_log::log_router_report(
        &pool,
        &ctx,
        "report",
        "【异步委派完成】检查完成",
        &blocks,
        Some(&source),
    )
    .await;
    event_log::log_router_report(
        &pool,
        &ctx,
        "report",
        "【异步委派完成】检查完成（补充）",
        &blocks,
        Some(&source),
    )
    .await;
    let events = repo::session_event::list_by_session(&pool, "source", None)
        .await
        .unwrap();
    let result = super::super::derive::derive_history(&events);
    assert!(result.issues.is_empty());
    assert_eq!(result.messages.len(), 1);
    assert_eq!(result.messages[0].incoming_source, Some(source));
    assert_eq!(result.messages[0].sender.as_ref().unwrap().agent_id, router);
    assert_eq!(result.messages[0].role, "assistant");
}
