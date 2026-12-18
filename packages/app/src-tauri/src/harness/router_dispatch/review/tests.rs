use super::*;
use crate::harness::router_dispatch::tests::{fixture, FakeProvider};
use std::sync::atomic::Ordering;

async fn add_child(pool: &SqlitePool, id: &str) {
    sqlx::query("INSERT INTO conversations (id,agent_id,project_id,parent_conversation_id,kind) VALUES (?,'b','p','source','delegation')")
        .bind(id).execute(pool).await.unwrap();
}

fn result(successful: bool) -> CompletedOutput {
    CompletedOutput {
        child_conversation_id: "child".into(),
        agent_id: "b".into(),
        agent_name: "B".into(),
        task: "检查报告".into(),
        finish_reason: if successful { "stop" } else { "abort" }.into(),
        final_text: if successful {
            "检查完成"
        } else {
            "未完成：需要权限"
        }
        .into(),
        successful,
    }
}

fn input<'a>(
    completed: &'a [CompletedOutput],
    continuable: &'a [ContinuableTarget],
) -> ReviewInput<'a> {
    ReviewInput {
        project_id: "p",
        source_conversation_id: "source",
        trigger_id: "trigger",
        original_goal: "检查报告",
        preferred_agent_id: None,
        completed,
        continuable,
        max_assignments: 3,
    }
}

#[tokio::test]
async fn complete_records_reproducible_model_snapshots_and_validated_status_without_answer() {
    let (pool, cmd, _) = fixture().await;
    add_child(&pool, "child").await;
    let provider =
        FakeProvider::output(r#"{"action":"complete","reason":"阶段完成，等待用户验收"}"#);
    let outputs = [result(true)];
    let decision = review_with_dependencies(
        &pool,
        &cmd,
        input(&outputs, &[]),
        &CancellationToken::new(),
        Some(&provider),
        None,
    )
    .await
    .unwrap();
    assert!(matches!(decision.action, ReviewAction::Complete { .. }));
    let snapshots: Vec<String> = sqlx::query_scalar("SELECT payload FROM session_events WHERE session_id = ? AND kind = 'router_model_call' ORDER BY seq")
        .bind(&decision.router_conversation_id).fetch_all(&pool).await.unwrap();
    assert_eq!(snapshots.len(), 2);
    let start: event_log::RouterModelCallPayload = serde_json::from_str(&snapshots[0]).unwrap();
    let finish: event_log::RouterModelCallPayload = serde_json::from_str(&snapshots[1]).unwrap();
    assert_eq!(start.call_id, finish.call_id);
    assert_eq!(start.decision_id, decision.decision_id);
    assert_eq!(start.phase, "started");
    assert_eq!(finish.phase, "finished");
    assert_eq!(finish.status, "succeeded");
    assert_eq!(start.model_profile_id.as_deref(), Some("profile"));
    assert_eq!(start.max_tokens, OUTPUT_TOKEN_LIMIT);
    assert!(start
        .messages
        .iter()
        .any(|m| m.content_text().contains("检查报告")));
    assert!(finish.output.as_ref().unwrap().contains("complete"));
    assert!(finish.duration_ms.is_some());
    assert!(snapshots
        .iter()
        .all(|raw| !raw.contains("secret-provider-key")));
    let events = crate::harness::router_dispatch::tests::audit(&pool, "source").await;
    assert_eq!(events[0].trigger.kind, "review");
    assert_eq!(events[0].phase, "completed");
    assert!(events[0].started_at.is_some());
    assert!(events[0].duration_ms.is_some());
    assert_eq!(events[0].model_attempts.len(), 1);
    assert_eq!(
        events[0].validated_plan.as_ref().unwrap()["action"],
        "complete"
    );
    assert!(record_dispatch(&pool, &decision, vec![]).await.is_err());
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE role = 'assistant'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "review judges status, never fabricates an answer");
    let events =
        repo::session_event::list_by_session(&pool, &decision.router_conversation_id, None)
            .await
            .unwrap();
    assert!(crate::harness::derive::derive_history(&events)
        .issues
        .is_empty());
}

#[test]
fn failed_child_forbids_replacement_but_complete_may_declare_coverage() {
    let failed = [result(false)];
    let allowed = [ContinuableTarget {
        child_conversation_id: "child".into(),
        agent_id: "b".into(),
    }];
    let candidates = [RouterCandidate {
        agent_id: "b".into(),
        name: "B".into(),
    }];
    let request = input(&failed, &allowed);
    for output in [
        r#"{"action":"assign","reason":"自动换人","assignments":[{"agent_id":"b","task":"重做"}]}"#,
        r#"{"action":"continue","reason":"替代任务","child_conversation_id":"other","task":"重做"}"#,
        r#"{"action":"spawn","reason":"新worker"}"#,
    ] {
        assert!(
            parse_review(output, &request, &candidates).is_err(),
            "{output}"
        );
    }
    // 失败子任务不再硬否决 complete：是否已被补齐归复核器判断，依据写进 reason；
    // 频道结论由 workflow::failed_children_note 点名失败者，不冒充全绿。
    let covered = parse_review(
        r#"{"action":"complete","reason":"失败子任务的内容已由其余结果补齐"}"#,
        &request,
        &candidates,
    )
    .unwrap();
    assert!(matches!(covered.0, ReviewAction::Complete { .. }));
    let continued = parse_review(r#"{"action":"continue","reason":"补充检查","child_conversation_id":"child","task":"继续原检查"}"#, &request, &candidates).unwrap();
    assert!(matches!(continued.0, ReviewAction::Continue { .. }));
    let blocked = parse_review(
        r#"{"action":"blocked","reason":"需要用户授予权限"}"#,
        &input(&failed, &[]),
        &candidates,
    )
    .unwrap();
    assert!(matches!(blocked.0, ReviewAction::Blocked { .. }));
    let recovered = [result(false), result(true)];
    assert!(parse_review(
        r#"{"action":"complete","reason":"补充检查已完成"}"#,
        &input(&recovered, &[]),
        &candidates
    )
    .is_ok());
    assert!(parse_review(r#"{"action":"assign","reason":"已完成，可写报告","assignments":[{"agent_id":"b","task":"撰写检查报告"}]}"#, &input(&recovered, &[]), &candidates).is_ok());
}

#[tokio::test]
async fn continuation_audit_reuses_actual_child_and_rejects_foreign_result_before_model() {
    let (pool, cmd, _) = fixture().await;
    add_child(&pool, "child").await;
    add_child(&pool, "foreign").await;
    let outputs = [result(false)];
    let allowed = [ContinuableTarget {
        child_conversation_id: "child".into(),
        agent_id: "b".into(),
    }];
    let provider = FakeProvider::output(
        r#"{"action":"continue","reason":"继续原任务","child_conversation_id":"child","task":"补齐检查"}"#,
    );
    let decision = review_with_dependencies(
        &pool,
        &cmd,
        input(&outputs, &allowed),
        &CancellationToken::new(),
        Some(&provider),
        None,
    )
    .await
    .unwrap();
    assert!(record_dispatch(
        &pool,
        &decision,
        vec![DispatchTarget {
            agent_id: "b".into(),
            child_conversation_id: "foreign".into()
        }]
    )
    .await
    .is_err());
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
    record_failure(&pool, &decision, &AppError::Cancelled)
        .await
        .unwrap();
    let events = crate::harness::router_dispatch::tests::audit(&pool, "source").await;
    assert_eq!(
        events.last().unwrap().targets[0].child_conversation_id,
        "child"
    );
    sqlx::query("UPDATE conversations SET parent_conversation_id = NULL WHERE id = 'child'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(review_with_dependencies(
        &pool,
        &cmd,
        input(&outputs, &allowed),
        &CancellationToken::new(),
        Some(&provider),
        None
    )
    .await
    .is_err());
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn call_audit_must_start_before_model_and_finish_before_executable_decision() {
    for phase in ["started", "finished"] {
        let (pool, cmd, _) = fixture().await;
        add_child(&pool, "child").await;
        sqlx::query(&format!("CREATE TRIGGER fail_call BEFORE INSERT ON session_events WHEN NEW.kind = 'router_model_call' AND json_extract(NEW.payload, '$.phase') = '{phase}' BEGIN SELECT RAISE(ABORT, 'audit unavailable'); END"))
            .execute(&pool).await.unwrap();
        let provider = FakeProvider::output(
            r#"{"action":"continue","reason":"继续","child_conversation_id":"child","task":"补充"}"#,
        );
        let outputs = [result(false)];
        let allowed = [ContinuableTarget {
            child_conversation_id: "child".into(),
            agent_id: "b".into(),
        }];
        assert!(review_with_dependencies(
            &pool,
            &cmd,
            input(&outputs, &allowed),
            &CancellationToken::new(),
            Some(&provider),
            None
        )
        .await
        .is_err());
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            usize::from(phase == "finished")
        );
        let planned: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_events WHERE kind = 'router_decision' AND json_extract(payload,'$.phase') = 'planned'").fetch_one(&pool).await.unwrap();
        assert_eq!(planned, 0);
    }
}

#[test]
fn bounded_utf8_summary_keeps_failure_status_and_marks_missing_output() {
    let mut failed = result(false);
    failed.final_text = "重要错误".repeat(2000);
    let completed = [failed];
    let context = review_context(&input(&completed, &[]), &[]).unwrap();
    let value: serde_json::Value = serde_json::from_str(&context).unwrap();
    let item = &value["completed_outputs"][0];
    let text = item["final_text"].as_str().unwrap();
    assert!(text.len() <= 6000);
    assert!(text.contains("摘要已截断"));
    assert_eq!(item["successful"], false);
    assert_eq!(item["finish_reason"], "abort");
    assert_eq!(item["child_conversation_id"], "child");
}
