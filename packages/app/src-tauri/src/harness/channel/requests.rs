//! Private Agent requests enter the same channel task stream as direct input.
//! Origin is persisted before scheduling, so receipts are idempotent and reports
//! can return to the initiating private conversation without inventing a parent edge.

use sqlx::SqlitePool;
use tauri::Manager;

use crate::db::repo;
use crate::error::{AppError, AppResult};
use crate::harness::event_log::{self, IncomingSourceMeta, RouterRequestSubmittedPayload};
use crate::harness::mcp::client::ToolContext;
use crate::infra::protocol::ContentBlock;

#[derive(sqlx::FromRow)]
pub(super) struct Origin {
    pub origin_conversation_id: String,
    pub origin_agent_id: String,
}

pub(super) async fn origin(pool: &SqlitePool, message_id: &str) -> AppResult<Option<Origin>> {
    Ok(sqlx::query_as(
        "SELECT origin_conversation_id, origin_agent_id FROM router_requests WHERE id = ?",
    )
    .bind(message_id)
    .fetch_optional(pool)
    .await?)
}

pub(super) async fn submit(ctx: &ToolContext, task: &str) -> AppResult<String> {
    let app = ctx
        .app_handle
        .as_ref()
        .ok_or_else(|| AppError::Internal("Router 需要应用上下文".into()))?;
    let cancel = ctx
        .cancel
        .as_ref()
        .ok_or_else(|| AppError::Internal("Router 请求缺少取消令牌".into()))?;
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }
    let task = task.trim();
    if task.is_empty() || task.chars().count() > 16_000 {
        return Err(AppError::Validation(
            "协作任务为空或过长，请给出不超过 16000 字的自包含任务说明。".into(),
        ));
    }
    let parent = repo::conversation::get_by_id(&ctx.pool, &ctx.conv_id).await?;
    if parent.kind != "chat" || parent.agent_id != ctx.agent_id || parent.archived_at.is_some() {
        return Err(AppError::Validation(
            "只有项目内的普通会话可以向 Router 提交协作任务。".into(),
        ));
    }
    let project_id =
        parent.project_id.as_deref().ok_or_else(|| {
            AppError::Validation(
        "当前会话不属于项目，无法交给项目 Router。请指定 agent_id，或将会话加入项目后重试。".into())
        })?;
    let turn = ctx
        .turn_id
        .as_deref()
        .ok_or_else(|| AppError::Validation("协作请求缺少来源回合。".into()))?;
    let tool_id = ctx
        .tool_use_id
        .as_deref()
        .ok_or_else(|| AppError::Validation("协作请求缺少工具调用标识。".into()))?;
    let valid_turn: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM messages WHERE id = ? AND conversation_id = ? AND role = 'user')")
        .bind(turn).bind(&parent.id).fetch_one(&ctx.pool).await?;
    if !valid_turn {
        return Err(AppError::Validation(
            "协作请求的来源消息已不存在，请重新发送任务。".into(),
        ));
    }
    let channel = crate::commands::channel_cmd::ensure_channel_row(&ctx.pool, project_id)
        .await?
        .ok_or_else(|| {
            AppError::Validation("项目尚无成员，无法启动协作。请先在项目设置中添加 Agent。".into())
        })?;
    // Channel ensure establishes any legacy upgrade boundary before this new
    // request is persisted. All channels now use the same Router execution path.
    crate::commands::channel_cmd::ensure_project_router_for(
        &ctx.pool,
        project_id,
        Some(&ctx.agent_id),
    )
    .await?;
    let source_name = repo::agent::get_by_id(&ctx.pool, &ctx.agent_id).await?.name;
    let source = IncomingSourceMeta {
        source_conversation_id: parent.id.clone(),
        source_conversation_title: parent.title.clone(),
        source_agent_name: source_name,
    };
    let request = RouterRequestSubmittedPayload {
        v: 1,
        origin_conversation_id: parent.id.clone(),
        origin_agent_id: ctx.agent_id.clone(),
        origin_turn_id: turn.into(),
        origin_tool_use_id: tool_id.into(),
        channel_conversation_id: channel.id.clone(),
        channel_message_id: uuid::Uuid::new_v4().to_string(),
    };
    if cancel.is_cancelled() {
        return Err(AppError::Cancelled);
    }
    let (id, created) = persist_request(&ctx.pool, &request, task, &source).await?;
    if !created {
        let original_channel: String =
            sqlx::query_scalar("SELECT channel_conversation_id FROM router_requests WHERE id = ?")
                .bind(&id)
                .fetch_one(&ctx.pool)
                .await?;
        return Ok(receipt(&original_channel, &id));
    }
    // This is asynchronous acceptance. Parent completion/cancellation does not
    // stop the channel's independent request; stopping the channel does.
    let channel_id = channel.id.clone();
    let app = app.clone();
    let pool = ctx.pool.clone();
    tauri::async_runtime::spawn(async move {
        if !app
            .state::<crate::harness::chat_state::ChatState>()
            .is_streaming(&channel.id)
        {
            if let Err(error) = super::consume_backlog(&app, &pool, &channel).await {
                tracing::warn!(target: "ice_paw.router", conversation_id = %channel.id, "私聊转交后的频道消费失败: {error}");
            }
        }
    });
    Ok(receipt(&channel_id, &id))
}

/// The event facts and lookup projection commit together. Repeated tool calls
/// return the existing trigger, without appending an extra fact or launching again.
async fn persist_request(
    pool: &SqlitePool,
    request: &RouterRequestSubmittedPayload,
    task: &str,
    source: &IncomingSourceMeta,
) -> AppResult<(String, bool)> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM conversations origin JOIN conversations channel \
         ON channel.project_id = origin.project_id JOIN messages m ON m.conversation_id = origin.id \
         WHERE origin.id = ? AND origin.kind = 'chat' AND origin.agent_id = ? \
         AND origin.archived_at IS NULL AND channel.id = ? AND channel.kind = 'channel' \
         AND channel.archived_at IS NULL AND m.id = ? AND m.role = 'user')",
    ).bind(&request.origin_conversation_id).bind(&request.origin_agent_id)
        .bind(&request.channel_conversation_id).bind(&request.origin_turn_id)
        .fetch_one(&mut *tx).await?;
    if !valid || source.source_conversation_id != request.origin_conversation_id {
        return Err(AppError::Validation(
            "协作请求的来源或项目已变化，请检查会话后重试。".into(),
        ));
    }
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id FROM router_requests WHERE origin_conversation_id = ? AND origin_tool_use_id = ?",
    ).bind(&request.origin_conversation_id).bind(&request.origin_tool_use_id)
        .fetch_optional(&mut *tx).await?;
    if let Some(id) = existing {
        tx.commit().await?;
        return Ok((id, false));
    }
    let id = &request.channel_message_id;
    let channel_id = &request.channel_conversation_id;
    let blocks = vec![ContentBlock::text(task)];
    sqlx::query("INSERT INTO messages (id,conversation_id,role,content,content_blocks,incoming_source) VALUES (?,?,'user',?,?,?)")
        .bind(id).bind(channel_id).bind(task).bind(serde_json::to_string(&blocks)?)
        .bind(serde_json::to_string(source)?).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO router_requests (id,channel_conversation_id,origin_conversation_id,origin_agent_id,origin_turn_id,origin_tool_use_id) VALUES (?,?,?,?,?,?)")
        .bind(id).bind(channel_id).bind(&request.origin_conversation_id).bind(&request.origin_agent_id)
        .bind(&request.origin_turn_id).bind(&request.origin_tool_use_id).execute(&mut *tx).await?;
    let user = event_log::UserMessagePayload {
        v: 2,
        content: task.into(),
        blocks: event_log::refify_blocks(id, &blocks),
        incoming_source: Some(source.clone()),
    };
    repo::session_event::append_on(
        &mut tx,
        channel_id,
        event_log::kind::USER_MESSAGE,
        event_log::actor_user(),
        Some(id),
        Some(id),
        &serde_json::to_string(&user)?,
    )
    .await?;
    let actor = format!("agent:{}", request.origin_agent_id);
    repo::session_event::append_on(
        &mut tx,
        channel_id,
        event_log::kind::ROUTER_REQUEST_SUBMITTED,
        &actor,
        Some(id),
        Some(id),
        &serde_json::to_string(request)?,
    )
    .await?;
    // Origin-side copy makes the tool call traceable without requiring a channel
    // navigation; both copies carry the same channel_message_id as their fact ID.
    repo::session_event::append_on(
        &mut tx,
        &request.origin_conversation_id,
        event_log::kind::ROUTER_REQUEST_SUBMITTED,
        &actor,
        Some(&request.origin_turn_id),
        None,
        &serde_json::to_string(request)?,
    )
    .await?;
    tx.commit().await?;
    for (session, kind) in [
        (channel_id, event_log::kind::USER_MESSAGE),
        (channel_id, event_log::kind::ROUTER_REQUEST_SUBMITTED),
        (
            &request.origin_conversation_id,
            event_log::kind::ROUTER_REQUEST_SUBMITTED,
        ),
    ] {
        let _ = event_log::event_bus().send(event_log::SessionEventAppended {
            conversation_id: session.clone(),
            kind: kind.into(),
        });
    }
    Ok((id.clone(), true))
}

fn receipt(channel_id: &str, id: &str) -> String {
    serde_json::json!({
        "status": "accepted", "channel_conversation_id": channel_id, "task_ref": id,
        "note": "协作任务已提交项目频道，由 Router 统一分派和推进。结果会回到本会话；请结束当前回合或继续其它工作，不要轮询等待。可在项目频道查看任务或停止本批协作。"
    }).to_string()
}

/// A channel's agent_id is a member projection, not the Router's identity.
/// Existing Router identity can report results even if model settings changed
/// after execution; only a missing entity needs the normal creation path.
async fn report_source(
    pool: &SqlitePool,
    channel: &crate::db::models::ConversationRow,
    origin_agent_id: &str,
) -> AppResult<crate::harness::inbox::SourceInfo> {
    let project_id = channel.project_id.as_deref().filter(|_| channel.kind == "channel")
        .ok_or_else(|| AppError::Validation(
            "协作结果无法回传：来源频道的项目绑定已变化。结果已保留，请在项目频道查看并确认项目设置。".into(),
        ))?;
    let router_id: Option<String> =
        sqlx::query_scalar("SELECT agent_id FROM channel_routers WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    let router_id = match router_id {
        Some(id) => id,
        None => {
            crate::commands::channel_cmd::ensure_project_router_for(
                pool,
                project_id,
                Some(origin_agent_id),
            )
            .await?
        }
    };
    let router = repo::agent::get_by_id(pool, &router_id).await?;
    if router.agent_kind != "router" {
        return Err(AppError::Validation(
            "协作结果无法回传：项目 Router 身份绑定无效。结果已保留，请在项目频道查看并修复 Router 绑定。".into(),
        ));
    }
    Ok(crate::harness::inbox::SourceInfo {
        conv_id: channel.id.clone(),
        conv_title: channel.title.clone(),
        agent_id: router.id,
        agent_name: router.name,
        project_id: channel.project_id.clone(),
    })
}

pub(super) async fn report_to_origin(
    app: &tauri::AppHandle,
    pool: &SqlitePool,
    channel_id: &str,
    trigger_id: &str,
    content: &str,
) -> AppResult<()> {
    let Some(origin) = origin(pool, trigger_id).await? else {
        return Ok(());
    };
    let channel = repo::conversation::get_by_id(pool, channel_id).await?;
    let target = repo::conversation::get_by_id(pool, &origin.origin_conversation_id).await?;
    if target.project_id != channel.project_id
        || target.kind != "chat"
        || target.archived_at.is_some()
    {
        return Err(AppError::Validation(
            "原私聊已离开项目或归档，协作结果保留在项目频道。".into(),
        ));
    }
    let source = report_source(pool, &channel, &origin.origin_agent_id).await?;
    let content = crate::infra::strings::truncate_to_byte_boundary(
        content,
        7_000,
        Some("…（完整结果见项目频道）"),
    );
    crate::harness::inbox::deliver(app, pool, &source, &target.id, &content, false, true, false)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
