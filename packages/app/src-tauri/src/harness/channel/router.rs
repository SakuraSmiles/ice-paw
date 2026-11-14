//! Router-mode channel execution. The channel owns the cancellation tree and
//! writes only engine-generated notices/reports; child conversations do the work.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager};

use crate::commands::agent_cmd::AgentCmd;
use crate::db::models::ConversationRow;
use crate::db::repo::{self, message::TurnAnchor};
use crate::error::{AppError, AppResult};
use crate::harness::chat_state::ChatState;
use crate::harness::event_log::{self, EventCtx, IncomingSourceMeta};
use crate::harness::mcp::client::ToolContext;
use crate::harness::router_dispatch::{self, RouterInput};
use crate::harness::session_runner::TurnSummary;
use crate::infra::cancel::CancellationToken;
use crate::infra::protocol::ContentBlock;

// Internal wake-up only, not a persisted event vocabulary entry.
pub(super) const BATCH_SETTLED: &str = "router:batch-settled";

mod workflow;

fn claims() -> &'static Mutex<HashSet<String>> {
    static CLAIMS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    CLAIMS.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(super) struct ConsumeClaim(String);

impl ConsumeClaim {
    pub(super) fn acquire(id: &str) -> Option<Self> {
        claims()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string())
            .then(|| Self(id.to_string()))
    }
}

impl Drop for ConsumeClaim {
    fn drop(&mut self) {
        claims()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// Reports can arrive after newer user input. Their message position therefore
/// cannot be a consumption watermark; use the original audited trigger instead.
/// Mention events group under `chain:{head}` but retain the real user anchor in
/// `message_id`. Read that field without rewriting the existing event stream.
pub(super) async fn pending_anchors(pool: &SqlitePool, id: &str) -> AppResult<Vec<TurnAnchor>> {
    let migration_seq: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(seq) FROM session_events WHERE session_id = ? AND kind = 'channel_router_migrated'",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    let anchor: Option<String> = sqlx::query_scalar(
        "SELECT m.id FROM session_events e JOIN messages m ON m.id = CASE e.kind \
         WHEN 'router_decision' THEN e.turn_id WHEN 'channel_mention' THEN e.message_id \
         WHEN 'channel_router_migrated' THEN e.message_id END \
        AND m.conversation_id = e.session_id \
         WHERE e.session_id = ? AND e.kind IN ('router_decision', 'channel_mention', 'channel_router_migrated') \
         AND m.role = 'user' ORDER BY m.rowid DESC LIMIT 1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let mut pending = match anchor {
        Some(head) => repo::message::list_user_anchors_after(pool, id, &head).await?,
        // The upgrade boundary remains authoritative even if its message was
        // deleted. A late historical assistant report must not hide new input.
        None if migration_seq.is_some() => repo::message::list_turn_anchors(pool, id).await?,
        None => match repo::message::last_assistant_message_id(pool, id).await? {
            Some(head) => repo::message::list_user_anchors_after(pool, id, &head).await?,
            None => repo::message::list_turn_anchors(pool, id).await?,
        },
    };
    if let Some(seq) = migration_seq {
        // Message rowids can be reused after deletion. Only an actual user
        // input fact appended after cutover can become new work. Boot backfill
        // runs after SQL migrations: its synthetic historical facts never do.
        let new_inputs: HashSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT DISTINCT message_id FROM session_events \
             WHERE session_id = ? AND kind = 'user_message' AND seq > ? \
             AND actor != ? AND message_id IS NOT NULL",
        )
        .bind(id)
        .bind(seq)
        .bind(repo::session_event::BACKFILL_ACTOR)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        pending.retain(|anchor| new_inputs.contains(&anchor.message_id));
    }
    Ok(pending)
}

/// Never merge private requests with each other or with direct user messages:
/// their authorization inheritance and report destinations are independent.
pub(super) async fn isolate_request_batch(
    pool: &SqlitePool,
    mut backlog: Vec<TurnAnchor>,
) -> AppResult<Vec<TurnAnchor>> {
    for (index, anchor) in backlog.iter().enumerate() {
        if super::requests::origin(pool, &anchor.message_id)
            .await?
            .is_some()
        {
            backlog.truncate(index.max(1));
            break;
        }
    }
    Ok(backlog)
}

pub(super) async fn batch_mentions(
    pool: &SqlitePool,
    backlog: &[TurnAnchor],
    members: &[repo::project::ProjectMemberProfile],
) -> AppResult<Vec<String>> {
    let mut ids = Vec::new();
    let pairs: Vec<(String, String)> = members
        .iter()
        .map(|m| (m.agent_id.clone(), m.name.clone()))
        .collect();
    for anchor in backlog {
        // Agent-written private task text is data, not a user's @ escape hatch.
        if super::requests::origin(pool, &anchor.message_id)
            .await?
            .is_some()
        {
            continue;
        }
        if let Some(row) = repo::message::find_by_id(pool, &anchor.message_id).await? {
            let mut found = super::parse_agent_mentions(&row.content, &pairs, None);
            if let Ok(blocks) = serde_json::from_str::<Vec<ContentBlock>>(&row.content_blocks) {
                found.extend(blocks.into_iter().filter_map(|block| match block {
                    ContentBlock::Reference {
                        ref_kind,
                        target_id,
                        ..
                    } if ref_kind == "agent" => Some(target_id),
                    _ => None,
                }));
            }
            for id in found {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
    }
    Ok(ids)
}

pub(super) fn spawn(
    app: AppHandle,
    pool: SqlitePool,
    conv: ConversationRow,
    head: String,
    backlog: Vec<TurnAnchor>,
    cancel: CancellationToken,
) {
    tauri::async_runtime::spawn(async move {
        let state = app.state::<ChatState>().inner().clone();
        let guard = scopeguard::guard((), |_| {
            state.unregister(&conv.id);
            emit_state(&app, &conv.id, false);
            let _ = event_log::event_bus().send(event_log::SessionEventAppended {
                conversation_id: conv.id.clone(),
                kind: BATCH_SETTLED.into(),
            });
        });
        emit_state(&app, &conv.id, true);
        let execution = run(&app, &pool, &conv, &head, &backlog, &cancel);
        tokio::pin!(execution);
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                result = &mut execution => {
                    if let Err(error) = result {
                        // Decision/dispatch failures already have typed audit events.
                        // Do not log raw model/provider output or task contents.
                        tracing::warn!(target: "ice_paw.router", conversation_id = %conv.id,
                            cancelled = matches!(error, AppError::Cancelled), "频道 Router 批次未完成");
                        if !cancel.is_cancelled() || !matches!(error, AppError::Cancelled) {
                            let _ = app.emit("chat:router-failed", serde_json::json!({
                                "conversation_id": conv.id,
                                "message": "项目协作未能继续，调度、执行或记录写入发生错误。请查看频道轨迹；检查配置后可重新发送或引用任务结果继续。",
                            }));
                        }
                    }
                    break;
                }
                _ = heartbeat.tick() => emit_state(&app, &conv.id, true),
            }
        }
        drop(guard);
    });
}

fn emit_state(app: &AppHandle, id: &str, active: bool) {
    let _ = app.emit(
        "chat:router-state",
        serde_json::json!({
            "conversation_id": id, "active": active,
        }),
    );
}

async fn input_text(pool: &SqlitePool, backlog: &[TurnAnchor]) -> AppResult<String> {
    let mut texts = Vec::new();
    for anchor in backlog {
        let row = repo::message::find_by_id(pool, &anchor.message_id)
            .await?
            .ok_or_else(|| AppError::Validation("待调度的消息已不存在，请重新发送任务。".into()))?;
        let blocks: Vec<ContentBlock> = serde_json::from_str(&row.content_blocks)
            .map_err(|_| AppError::Validation("任务消息格式损坏，请重新发送任务。".into()))?;
        let block_text = ContentBlock::join_text(&blocks);
        let body = if block_text.trim().is_empty() {
            row.content
        } else {
            block_text
        };
        let has_media = blocks.iter().any(|b| {
            matches!(
                b,
                ContentBlock::Image { .. } | ContentBlock::Attachment { .. }
            )
        });
        texts.push(if has_media {
            format!("{body}\n[本条附有图片或文件，执行任务时将一并转交；请根据任务描述选人。]")
        } else {
            body
        });
    }
    Ok(texts.join("\n\n"))
}

async fn run(
    app: &AppHandle,
    pool: &SqlitePool,
    conv: &ConversationRow,
    head: &str,
    backlog: &[TurnAnchor],
    cancel: &CancellationToken,
) -> AppResult<()> {
    // Any early return after accepting a child must cancel the remaining tree.
    let _cancel_on_exit = scopeguard::guard(cancel.clone(), |token| token.cancel());
    let text = input_text(pool, backlog).await?;
    let agent_cmd = app.state::<Arc<dyn AgentCmd>>().inner().clone();
    let origin = super::requests::origin(pool, head).await?;
    let resolver =
        crate::harness::fallback_plan::ProfileFallbackResolver::new(app.clone(), pool.clone());
    let input = RouterInput {
        project_id: conv.project_id.as_deref().unwrap_or_default(),
        source_conversation_id: &conv.id,
        trigger_id: head,
        trigger_kind: "message",
        text: &text,
        exclude_agent_id: None,
        preferred_agent_id: origin.as_ref().map(|o| o.origin_agent_id.as_str()),
        max_assignments: 3,
    };
    let decision_result = match followup_target(pool, conv, backlog).await? {
        FollowupTarget::None => router_dispatch::decide_with_fallback(pool, agent_cmd.as_ref(), input, cancel, &resolver).await,
        FollowupTarget::Single(child_id) => router_dispatch::decide_followup(pool, input, &child_id).await,
        FollowupTarget::Ambiguous => router_dispatch::reject_request(pool, input,
            "这条消息引用了多个不同任务，暂未继续执行。请分别引用一个任务并说明下一步要求，避免把变更投给错误的执行者。").await,
    };
    let decision = match decision_result {
        Ok(decision) => decision,
        Err(error) => {
            let notice = if cancel.is_cancelled() {
                "项目协作已停止，原任务已保留在频道。需要继续时请重新发送任务。"
            } else {
                "Router 暂时无法调度，任务已保留在项目频道。请检查 Router 模型配置后重试，或在频道 @ 指定成员处理。"
            };
            let _ = super::requests::report_to_origin(app, pool, &conv.id, head, notice).await;
            return Err(error);
        }
    };
    let source_ids: Vec<String> = backlog.iter().map(|a| a.message_id.clone()).collect();
    let ctx = ToolContext {
        conv_id: conv.id.clone(),
        agent_id: decision.router_agent_id.clone(),
        project_id: conv.project_id.clone(),
        workspace: None,
        pool: pool.clone(),
        api_key: None,
        app_handle: Some(app.clone()),
        proposal_registry: None,
        turn_id: Some(head.to_string()),
        cancel: Some(cancel.clone()),
        tool_use_id: None,
    };
    workflow::execute(
        app,
        pool,
        conv,
        head,
        &text,
        &ctx,
        &source_ids,
        decision,
        origin.as_ref().map(|o| o.origin_agent_id.as_str()),
        agent_cmd.as_ref(),
        &resolver,
    )
    .await
}

#[derive(Debug, PartialEq, Eq)]
enum FollowupTarget {
    None,
    Single(String),
    Ambiguous,
}

async fn followup_target(
    pool: &SqlitePool,
    conv: &ConversationRow,
    backlog: &[TurnAnchor],
) -> AppResult<FollowupTarget> {
    let mut targets = HashSet::new();
    for anchor in backlog {
        if super::requests::origin(pool, &anchor.message_id)
            .await?
            .is_some()
        {
            continue;
        }
        let Some(message) = repo::message::find_by_id(pool, &anchor.message_id).await? else {
            continue;
        };
        let blocks: Vec<ContentBlock> = serde_json::from_str(&message.content_blocks)?;
        for block in blocks {
            let ContentBlock::Reference {
                ref_kind,
                target_id,
                ..
            } = block
            else {
                continue;
            };
            if ref_kind != "message" {
                continue;
            }
            let Some(report) = repo::message::find_by_id(pool, &target_id).await? else {
                continue;
            };
            if report.role != "assistant" || report.conversation_id != conv.id {
                continue;
            }
            let sender_is_router: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM channel_routers r JOIN agents a ON a.id = r.agent_id WHERE r.project_id = ? AND r.agent_id = ? AND a.agent_kind = 'router')")
                .bind(&conv.project_id).bind(&report.sender_agent_id).fetch_one(pool).await?;
            if !sender_is_router {
                continue;
            }
            let Some(source) = report
                .incoming_source
                .as_deref()
                .and_then(|raw| serde_json::from_str::<IncomingSourceMeta>(raw).ok())
            else {
                continue;
            };
            let Ok(child) =
                repo::conversation::get_by_id(pool, &source.source_conversation_id).await
            else {
                continue;
            };
            if child.parent_conversation_id.as_deref() == Some(conv.id.as_str())
                && child.project_id == conv.project_id
                && matches!(child.kind.as_str(), "delegation" | "worker")
            {
                targets.insert(child.id);
            }
        }
    }
    Ok(match targets.len() {
        0 => FollowupTarget::None,
        1 => FollowupTarget::Single(targets.into_iter().next().expect("one target")),
        _ => FollowupTarget::Ambiguous,
    })
}

fn completion_text(name: &str, title: &str, summary: Option<&TurnSummary>) -> String {
    match summary {
        Some(s) if s.error.is_none() && crate::harness::mcp::delegate::is_normal_completion(&s.finish_reason)
            && !s.final_text.trim().is_empty() => {
            let text = crate::infra::strings::truncate_to_byte_boundary(s.final_text.trim(), 6_000, Some("…（完整结果见任务会话）"));
            format!("【异步委派完成】{name} 已提交任务「{title}」的结果，待你验收。\n\n{text}")
        }
        Some(s) => format!("【异步委派异常结束】{name} 的任务「{title}」未产出可确认的完整结果（{}，{} 轮）。请查看任务轨迹后重试或调整要求。", s.finish_reason, s.rounds),
        None => format!("【异步委派异常结束】{name} 的任务「{title}」中断，未收到完成信号。已保存的过程可在任务会话查看，请检查后重试。"),
    }
}

async fn write_report(
    app: &AppHandle,
    pool: &SqlitePool,
    ctx: &EventCtx,
    content: &str,
    source: Option<&IncomingSourceMeta>,
) -> AppResult<()> {
    let id = uuid::Uuid::new_v4().to_string();
    persist_report(pool, ctx, &id, content, source).await?;
    let _ = app.emit(
        "chat:router-report",
        serde_json::json!({"conversation_id": ctx.conv_id, "message_id": id}),
    );
    Ok(())
}

async fn persist_report(
    pool: &SqlitePool,
    ctx: &EventCtx,
    id: &str,
    content: &str,
    source: Option<&IncomingSourceMeta>,
) -> AppResult<()> {
    let blocks = vec![ContentBlock::Text {
        text: content.to_string(),
    }];
    let payload = event_log::AssistantMessagePayload {
        v: 2,
        model: None,
        content: content.into(),
        blocks: event_log::refify_blocks(id, &blocks),
        token_count: None,
        duration_ms: None,
        sender: ctx.sender_meta(),
        incoming_source: source.cloned(),
        round: 0,
        continuation: false,
    };
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("INSERT INTO messages (id,conversation_id,role,content,content_blocks,sender_agent_id,incoming_source) VALUES (?,?,'assistant',?,?,?,?)")
        .bind(id).bind(&ctx.conv_id).bind(content).bind(serde_json::to_string(&blocks)?)
        .bind(&ctx.agent_id).bind(source.map(serde_json::to_string).transpose()?).execute(&mut *tx).await?;
    repo::session_event::append_on(
        &mut tx,
        &ctx.conv_id,
        event_log::kind::ASSISTANT_MESSAGE,
        &ctx.agent_actor(),
        Some(&ctx.turn_id),
        Some(id),
        &serde_json::to_string(&payload)?,
    )
    .await?;
    sqlx::query("UPDATE conversations SET updated_at = datetime('now') WHERE id = ?")
        .bind(&ctx.conv_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let _ = event_log::event_bus().send(event_log::SessionEventAppended {
        conversation_id: ctx.conv_id.clone(),
        kind: event_log::kind::ASSISTANT_MESSAGE.into(),
    });
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod pending_anchor_tests;
