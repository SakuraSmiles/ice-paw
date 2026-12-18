//! Continue an existing Router child without changing its actor or resetting its
//! lifetime budget. Every continuation is a new turn in the same event stream.

use std::collections::HashMap;
use std::sync::Arc;

use sqlx::SqlitePool;
use tauri::Manager;
use uuid::Uuid;

use crate::commands::agent_cmd::AgentCmd;
use crate::db::{models::AgentRow, repo};
use crate::error::{AppError, AppResult};
use crate::harness::chat_state::ChatState;
use crate::harness::event_log::{
    RouterAttachmentAccessPayload, RouterChildExecutionIdentity, TurnContextPayload,
    TurnEndedPayload,
};
use crate::harness::read_route::ReadRouteRegistry;
use crate::harness::session_runner::{self, AgentTurnInput, TurnEnv};

use super::super::client::ToolContext;
use super::super::{McpRegistry, McpServerManager};
use super::{child_input, monitor_member_completion, router_slots, ChildExecution};

const ROUTER_CHILD_BUDGET_CAP: u64 = 500_000;

fn set_turn_cap(agent: &mut AgentRow, cap: u64) -> AppResult<()> {
    let mut extra: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&agent.extra_params).map_err(|_| {
            AppError::Validation("任务预算配置无法读取，请修复 Agent 配置后重试".into())
        })?;
    extra.insert("max_total_tokens".into(), serde_json::json!(cap));
    agent.extra_params = serde_json::to_string(&extra)
        .map_err(|e| AppError::Internal(format!("任务预算配置序列化失败: {e}")))?;
    Ok(())
}

/// Preserve smaller explicit limits; autonomous child turns also have a finite
/// default. This modifies the turn snapshot only, never the Agent's settings.
pub(crate) fn bound_initial_budget(agent: &mut AgentRow) -> AppResult<()> {
    let cap = agent
        .max_total_tokens()
        .map(|cap| cap as u64)
        .unwrap_or_else(|| {
            agent
                .context_window
                .filter(|window| *window > 0)
                .map(|window| window as u64)
                .or_else(|| {
                    crate::harness::capabilities::context_window(
                        &agent.provider,
                        &agent.model,
                        agent.model_profile_id.as_deref(),
                    )
                    .map(|window| window as u64)
                })
                .unwrap_or(128_000)
                .saturating_mul(3)
        })
        .min(ROUTER_CHILD_BUDGET_CAP);
    if cap == 0 {
        return Err(AppError::Validation(
            "任务预算已耗尽，不能启动新的自动执行回合".into(),
        ));
    }
    set_turn_cap(agent, cap)
}

async fn remaining_budget(pool: &SqlitePool, child_id: &str) -> AppResult<u64> {
    let initial: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM session_events WHERE session_id = ? AND kind = 'turn_context' ORDER BY seq ASC LIMIT 1",
    ).bind(child_id).fetch_optional(pool).await?;
    let initial: TurnContextPayload =
        serde_json::from_str(&initial.ok_or_else(unknown_budget)?).map_err(|_| unknown_budget())?;
    let cap = initial
        .budget_max_tokens
        .filter(|cap| *cap > 0)
        .ok_or_else(unknown_budget)?;
    let ended: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT turn_id, payload FROM session_events WHERE session_id = ? AND kind = 'turn_ended' ORDER BY seq ASC",
    ).bind(child_id).fetch_all(pool).await?;
    let mut turns = HashMap::new();
    for (turn_id, payload) in ended {
        let turn_id = turn_id
            .filter(|id| !id.is_empty())
            .ok_or_else(unknown_budget)?;
        let payload: TurnEndedPayload =
            serde_json::from_str(&payload).map_err(|_| unknown_budget())?;
        turns.insert(turn_id, payload);
    }
    if turns.is_empty() {
        return Err(unknown_budget());
    }
    let mut spent = 0_u64;
    for turn in turns.values() {
        match &turn.usage {
            Some(usage) => {
                spent = spent.saturating_add(crate::harness::budget::billed_tokens(
                    usage.prompt_tokens as u64,
                    usage.cached_tokens as u64,
                    usage.completion_tokens as u64,
                ));
            }
            None if turn.rounds == 0 => {}
            None => return Err(unknown_budget()),
        }
    }
    let remaining = cap.min(ROUTER_CHILD_BUDGET_CAP).saturating_sub(spent);
    if remaining == 0 {
        return Err(AppError::Validation(
            "任务预算已耗尽：同一任务的历史消耗已达到上限，不能通过重试重新获得预算。请检查结果后手动安排后续任务".into(),
        ));
    }
    Ok(remaining)
}

fn unknown_budget() -> AppError {
    AppError::Validation(
        "无法确认任务剩余预算：历史消耗记录缺失或无效，已停止自动续跑。请查看任务轨迹后手动安排后续任务".into(),
    )
}

async fn verify_execution_identity(
    pool: &SqlitePool,
    child_id: &str,
    current: &RouterChildExecutionIdentity,
) -> AppResult<()> {
    let changed = || {
        AppError::Validation(
        "任务执行配置已变化或无法确认：自动续跑必须沿用原 Agent、模型配置与工作目录。请检查配置并确认后重新安排任务，Key 轮换不受此限制".into(),
    )
    };
    let audit: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM session_events WHERE session_id = ? AND kind = 'router_attachment_access' ORDER BY seq ASC LIMIT 1",
    ).bind(child_id).fetch_optional(pool).await?;
    let audit: RouterAttachmentAccessPayload =
        serde_json::from_str(&audit.ok_or_else(changed)?).map_err(|_| changed())?;
    let original = audit.execution.ok_or_else(changed)?;
    if audit.v != 1
        || original.agent_id != current.agent_id
        || original.model_profile_id != current.model_profile_id
        || original.provider != current.provider
        || original.model != current.model
        || original.workspace_path != current.workspace_path
    {
        return Err(changed());
    }
    let context: Option<String> = sqlx::query_scalar(
        "SELECT payload FROM session_events WHERE session_id = ? AND kind = 'turn_context' ORDER BY seq ASC LIMIT 1",
    ).bind(child_id).fetch_optional(pool).await?;
    let context: TurnContextPayload =
        serde_json::from_str(&context.ok_or_else(changed)?).map_err(|_| changed())?;
    if context.provider != original.provider || context.effective_model != original.model {
        return Err(changed());
    }
    Ok(())
}

pub(crate) async fn resume_child(
    ctx: &ToolContext,
    child_id: &str,
    task: &str,
) -> AppResult<ChildExecution> {
    super::validate_task(task)?;
    let parent = repo::conversation::get_by_id(&ctx.pool, &ctx.conv_id).await?;
    if !super::validate_execution_parent(ctx, &parent).await? {
        return Err(AppError::Validation(
            "只有项目频道 Router 可以自动续跑已有任务".into(),
        ));
    }
    let child = repo::conversation::get_by_id(&ctx.pool, child_id).await?;
    if !matches!(child.kind.as_str(), "delegation" | "worker")
        || child.parent_conversation_id.as_deref() != Some(ctx.conv_id.as_str())
        || child.project_id != parent.project_id
        || child.initiator_agent_id.as_deref() != Some(ctx.agent_id.as_str())
        || child.archived_at.is_some()
    {
        return Err(AppError::Validation(
            "任务不属于当前 Router，不能自动续跑或更换执行人".into(),
        ));
    }
    let app = ctx
        .app_handle
        .clone()
        .ok_or_else(|| AppError::Internal("任务续跑缺少 App 上下文".into()))?;
    let parent_cancel = ctx
        .cancel
        .as_ref()
        .ok_or_else(|| AppError::Internal("任务续跑缺少取消令牌".into()))?;
    let child_cancel = parent_cancel.child_token();
    let chat_state = app.state::<ChatState>().inner().clone();
    chat_state.start_with_token(child_id, child_cancel.clone())?;
    let cancel_guard = scopeguard::guard((), |_| chat_state.unregister(child_id));
    // Reserve this child before waiting for a project slot. Otherwise two
    // simultaneous resumes could queue and both run sequentially as duplicates.
    let permit = router_slots::acquire(parent.project_id.as_deref(), &child_cancel).await?;

    let agent_cmd = app.state::<Arc<dyn AgentCmd>>().inner().clone();
    let mut creds = agent_cmd.get_with_credentials(&child.agent_id).await?;
    verify_execution_identity(
        &ctx.pool,
        child_id,
        &child_input::execution_identity(&creds.agent),
    )
    .await?;
    let remaining = remaining_budget(&ctx.pool, child_id).await?;
    let configured = creds
        .agent
        .max_total_tokens()
        .map(|cap| cap as u64)
        .unwrap_or(remaining);
    let remaining = remaining.min(configured);
    if remaining == 0 {
        return Err(unknown_budget());
    }
    set_turn_cap(&mut creds.agent, remaining)?;
    let provider = crate::harness::provider::create_provider(
        &creds.agent.provider,
        &creds.agent.model,
        creds.base_url.as_deref(),
        creds.agent.cache_prompt != 0,
    )?;

    let source = child_input::prepare(ctx, true, task, &[]).await?;
    let approval_source = source.approval_source(ctx).await?;
    let auto = crate::harness::auto_approve::global();
    // An explicit off switch on this child must never be revived by its origin.
    let auto_approved = auto.is_on(child_id).await && auto.is_on(&approval_source).await;
    sqlx::query("UPDATE conversations SET auto_approve = ? WHERE id = ?")
        .bind(i32::from(auto_approved))
        .bind(child_id)
        .execute(&ctx.pool)
        .await?;
    auto.set(child_id, auto_approved).await;
    let initial_turn_id = Uuid::new_v4().to_string();
    router_slots::check_cancelled(&child_cancel)?;
    super::validate_execution_parent(ctx, &parent).await?;
    source
        .record_access(
            ctx,
            child_id,
            &initial_turn_id,
            child_input::execution_identity(&creds.agent),
        )
        .await?;
    let done_rx = session_runner::run_agent_turn(
        &TurnEnv {
            emitter: crate::harness::r#loop::emitter::tauri_emitter(
                app.clone(),
                child_id.to_string(),
            ),
            tool_app: Some(app.clone()),
            pool: ctx.pool.clone(),
            route_registry: app.state::<ReadRouteRegistry>().inner(),
            chat_state: chat_state.clone(),
            global_registry: Arc::clone(app.state::<Arc<McpRegistry>>().inner()),
            mcp_manager: Arc::clone(app.state::<Arc<McpServerManager>>().inner()),
            auth_registry: app
                .state::<crate::harness::tool_executor::ToolAuthRegistry>()
                .inner()
                .clone(),
            auth_sessions: app
                .state::<crate::harness::authority::AuthSessionRegistry>()
                .inner()
                .clone(),
        },
        AgentTurnInput {
            conv: child.clone(),
            agent: creds.agent.clone(),
            hooks: creds.hooks,
            word_style_profile: creds.word_style_profile,
            provider,
            api_key: creds.api_key,
            user_msg_id: initial_turn_id.clone(),
            content_text: task.to_string(),
            relevance_query: None,
            llm_blocks: source.blocks.clone(),
            persist_blocks: source.blocks,
            attach_db_inputs: Vec::new(),
            attach_file_inputs: Vec::new(),
            emit_user_blocks: false,
            incoming_source: None,
            sender_name: None,
            pre_materialized: false,
            tools_enabled: true,
            model_override: None,
            cancel_token: child_cancel.clone(),
            fallback: crate::harness::fallback_plan::delegation_fallback_plan(
                &app,
                &ctx.pool,
                &creds.agent,
                &ctx.agent_id,
            )
            .await,
        },
    )
    .await?;
    scopeguard::ScopeGuard::into_inner(cancel_guard);
    let done_rx = if child.kind == "worker" {
        super::super::worker_tools::monitor_worker_completion(
            chat_state,
            ctx.pool.clone(),
            initial_turn_id,
            ctx.agent_id.clone(),
            child_id.to_string(),
            child.agent_id.clone(),
            done_rx,
            permit,
        )
    } else {
        monitor_member_completion(done_rx, permit)
    };
    Ok(ChildExecution {
        child_conversation_id: child_id.to_string(),
        agent_id: child.agent_id,
        agent_name: creds.agent.name,
        cancel_token: child_cancel,
        done_rx,
    })
}

#[cfg(test)]
mod tests;
