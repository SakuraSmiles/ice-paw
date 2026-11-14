//! Explicit channel-to-child source transfer. A reference is presentation only;
//! attachment access additionally requires a durable, engine-written capability.

use sqlx::SqlitePool;

use crate::db::repo;
use crate::error::{AppError, AppResult};
use crate::harness::event_log::{
    self, EventCtx, RouterAttachmentAccessPayload, RouterChildExecutionIdentity,
};
use crate::infra::protocol::ContentBlock;

use super::super::client::ToolContext;

pub(crate) struct PreparedInput {
    pub blocks: Vec<ContentBlock>,
    source_message_ids: Vec<String>,
}

impl PreparedInput {
    /// A request's originating chat supplies its automatic-approval preference;
    /// the visible channel never inherits that preference permanently. Mixing
    /// sources with different authorization owners is refused before launch.
    pub async fn approval_source(&self, ctx: &ToolContext) -> AppResult<String> {
        let mut owner: Option<String> = None;
        for source_id in self.source_message_ids.iter().chain(ctx.turn_id.iter()) {
            let origin: Option<String> = sqlx::query_scalar(
                "SELECT origin_conversation_id FROM router_requests WHERE id = ? AND channel_conversation_id = ?",
            )
            .bind(source_id)
            .bind(&ctx.conv_id)
            .fetch_optional(&ctx.pool)
            .await?;
            let source_owner = origin.unwrap_or_else(|| ctx.conv_id.clone());
            if owner
                .as_ref()
                .is_some_and(|previous| previous != &source_owner)
            {
                return Err(AppError::Validation(
                    "Router 任务来源不能混合授权：请分别处理频道消息与不同私聊发起的任务".into(),
                ));
            }
            owner = Some(source_owner);
        }
        Ok(owner.unwrap_or_else(|| ctx.conv_id.clone()))
    }

    /// Persist before starting the child. A failed write is a failed launch.
    pub async fn record_access(
        &self,
        ctx: &ToolContext,
        child_id: &str,
        initial_message_id: &str,
        execution: RouterChildExecutionIdentity,
    ) -> AppResult<()> {
        if self.source_message_ids.is_empty() {
            return Ok(());
        }
        event_log::log_router_attachment_access(
            &ctx.pool,
            &EventCtx::new(child_id, initial_message_id, &ctx.agent_id),
            &RouterAttachmentAccessPayload {
                v: 1,
                parent_conversation_id: ctx.conv_id.clone(),
                source_message_ids: self.source_message_ids.clone(),
                initial_message_id: initial_message_id.to_string(),
                execution: Some(execution),
            },
        )
        .await
    }
}

pub(crate) fn execution_identity(
    agent: &crate::db::models::AgentRow,
) -> RouterChildExecutionIdentity {
    RouterChildExecutionIdentity {
        agent_id: agent.id.clone(),
        model_profile_id: agent.model_profile_id.clone(),
        provider: agent.provider.clone(),
        model: agent.model.clone(),
        workspace_path: agent.workspace_path.clone(),
    }
}

pub(crate) async fn prepare(
    ctx: &ToolContext,
    channel_router: bool,
    task: &str,
    source_ids: &[String],
) -> AppResult<PreparedInput> {
    let mut prepared = PreparedInput {
        blocks: vec![ContentBlock::text(task)],
        source_message_ids: Vec::new(),
    };
    if !channel_router {
        if !source_ids.is_empty() {
            return Err(AppError::Validation(
                "附件转交失败：只有频道 Router 可以显式转交频道资料".into(),
            ));
        }
        return Ok(prepared);
    }
    let default_source = ctx.turn_id.clone().into_iter().collect::<Vec<_>>();
    let source_ids = if source_ids.is_empty() {
        &default_source
    } else {
        source_ids
    };
    for source_id in source_ids {
        if prepared.source_message_ids.contains(source_id) {
            continue;
        }
        let source = repo::message::find_by_id(&ctx.pool, source_id)
            .await?
            .ok_or_else(|| AppError::Validation("频道资料已删除，请重新发送任务及附件".into()))?;
        if !valid_channel_source(&ctx.pool, &ctx.conv_id, source_id).await? {
            return Err(AppError::Validation(
                "附件转交失败：来源必须是当前频道的用户消息或已登记任务，请重新发送任务及附件"
                    .into(),
            ));
        }
        // Read the original shape too: failed image hydration must be visible,
        // rather than silently turning an image-only job into an empty task.
        let raw: String = sqlx::query_scalar("SELECT content_blocks FROM messages WHERE id = ?")
            .bind(source_id)
            .fetch_one(&ctx.pool)
            .await?;
        let raw_blocks: Vec<serde_json::Value> = serde_json::from_str(&raw)
            .map_err(|_| AppError::Validation("频道资料格式损坏，请重新发送任务及附件".into()))?;
        let mut blocks: Vec<ContentBlock> = serde_json::from_str(&source.content_blocks)
            .map_err(|_| AppError::Validation("频道资料无法读取，请重新发送任务及附件".into()))?;
        let original_images = raw_blocks.iter().filter(|b| b["type"] == "image").count();
        let restored_images = blocks
            .iter()
            .filter(|b| matches!(b, ContentBlock::Image { data, .. } if !data.is_empty()))
            .count();
        if original_images != restored_images {
            return Err(AppError::Validation(
                "频道图片无法转交：原始图片已不可用，请重新添加图片后发送任务".into(),
            ));
        }
        if blocks.is_empty() && !source.content.is_empty() {
            blocks.push(ContentBlock::text(source.content));
        }
        if blocks.iter().any(|b| {
            matches!(
                b,
                ContentBlock::ToolUse { .. }
                    | ContentBlock::ToolResult { .. }
                    | ContentBlock::Thinking { .. }
            )
        }) {
            return Err(AppError::Validation(
                "频道资料不是用户输入，不能转交为任务来源".into(),
            ));
        }
        prepared.blocks.push(ContentBlock::reference(
            "message",
            source_id,
            "频道任务来源",
        ));
        prepared.blocks.push(ContentBlock::text(format!(
            "以下是任务来源资料（频道 {}，消息 {}）；分页附件工具仍使用该来源 message_id。",
            ctx.conv_id, source_id,
        )));
        prepared.blocks.extend(blocks);
        prepared.source_message_ids.push(source_id.clone());
    }
    Ok(prepared)
}

/// Private-chat requests are engine-registered, not ordinary agent inbox input.
/// The stored relationship is authoritative; copying an incoming_source string
/// or a reference block alone never makes a message an eligible trigger.
pub(crate) async fn valid_channel_source(
    pool: &SqlitePool,
    channel_id: &str,
    message_id: &str,
) -> AppResult<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM messages m \
         JOIN conversations c ON c.id = m.conversation_id \
         WHERE m.id = ? AND c.id = ? AND c.kind = 'channel' AND m.role = 'user' \
           AND ((m.incoming_source IS NULL AND m.sender_agent_id IS NULL) \
             OR EXISTS(SELECT 1 FROM router_requests r \
                JOIN conversations origin ON origin.id = r.origin_conversation_id \
                WHERE r.id = m.id AND r.channel_conversation_id = c.id \
                  AND origin.kind = 'chat' AND c.project_id IS NOT NULL \
                  AND origin.project_id = c.project_id \
                  AND origin.agent_id = r.origin_agent_id \
                  AND m.sender_agent_id IS NULL \
                  AND json_valid(m.incoming_source) \
                  AND json_extract(m.incoming_source, '$.source_conversation_id') = r.origin_conversation_id)))",
    )
    .bind(message_id)
    .bind(channel_id)
    .fetch_one(pool)
    .await?)
}

/// Keep the original same-conversation access. Cross-conversation reads are
/// limited to parent-channel sources granted before a specific child input turn.
pub(crate) async fn ensure_attachment_access(
    pool: &SqlitePool,
    conversation_id: &str,
    source_message_id: &str,
) -> AppResult<()> {
    let source_conv = repo::message::conversation_id(pool, source_message_id)
        .await?
        .ok_or_else(|| AppError::Validation("消息不存在或附件已删除".into()))?;
    if source_conv == conversation_id {
        return Ok(());
    }
    let relation: Option<(String, String)> = sqlx::query_as(
        "SELECT c.parent_conversation_id, c.initiator_agent_id FROM conversations c \
         JOIN conversations p ON p.id = c.parent_conversation_id \
         JOIN messages m ON m.conversation_id = p.id \
         WHERE c.id = ? AND c.kind IN ('delegation', 'worker') \
           AND p.kind = 'channel' AND c.project_id IS NOT NULL \
           AND c.project_id = p.project_id AND p.id = ? AND m.id = ?",
    )
    .bind(conversation_id)
    .bind(&source_conv)
    .bind(source_message_id)
    .fetch_optional(pool)
    .await?;
    let Some((parent_id, creator_id)) = relation else {
        return Err(access_denied());
    };
    if !valid_channel_source(pool, &parent_id, source_message_id).await? {
        return Err(access_denied());
    }
    let facts: Vec<(Option<String>, String)> = sqlx::query_as(
        "SELECT grant.turn_id, grant.payload FROM session_events grant \
         WHERE grant.session_id = ? AND grant.kind = ? AND grant.actor = ? \
           AND grant.seq < (SELECT MIN(input.seq) FROM session_events input \
             WHERE input.session_id = grant.session_id AND input.kind = 'user_message' \
               AND input.actor = 'user' AND input.message_id = grant.turn_id \
               AND input.turn_id = grant.turn_id) \
         ORDER BY grant.seq ASC",
    )
    .bind(conversation_id)
    .bind(event_log::kind::ROUTER_ATTACHMENT_ACCESS)
    .bind(format!("agent:{creator_id}"))
    .fetch_all(pool)
    .await?;
    for (turn_id, json) in facts {
        let Ok(grant) = serde_json::from_str::<RouterAttachmentAccessPayload>(&json) else {
            continue;
        };
        if grant.v != 1
            || grant.parent_conversation_id != parent_id
            || turn_id.as_deref() != Some(grant.initial_message_id.as_str())
            || !grant
                .source_message_ids
                .iter()
                .any(|id| id == source_message_id)
        {
            continue;
        }
        let Some(input) = repo::message::find_by_id(pool, &grant.initial_message_id).await? else {
            continue;
        };
        if input.conversation_id != conversation_id
            || input.role != "user"
            || input.incoming_source.is_some()
            || input.sender_agent_id.is_some()
        {
            continue;
        }
        let Ok(blocks) = serde_json::from_str::<Vec<ContentBlock>>(&input.content_blocks) else {
            continue;
        };
        if blocks.iter().any(|block| matches!(block, ContentBlock::Reference { ref_kind, target_id, .. } if ref_kind == "message" && target_id == source_message_id)) {
            return Ok(());
        }
    }
    Err(access_denied())
}

fn access_denied() -> AppError {
    AppError::Validation(
        "无权读取其它会话的附件：该资料未由频道明确转交给本任务，请让用户重新提供附件".into(),
    )
}

#[cfg(test)]
mod tests;
