//! Unnamed private-chat delegation enters the project's channel lifecycle.
//! It must not launch a child attached to the private chat itself.

use crate::db::repo;
use crate::error::{AppError, AppResult};

use super::super::client::ToolContext;

pub(super) async fn submit(ctx: &ToolContext, task: &str) -> AppResult<String> {
    let parent = repo::conversation::get_by_id(&ctx.pool, &ctx.conv_id).await?;
    if super::validate_execution_parent(ctx, &parent).await? {
        return Err(AppError::Validation(
            "频道 Router 应使用引擎分派接口，不能再次提交未指名委派".into(),
        ));
    }
    if parent.project_id.is_none() {
        return Err(AppError::Validation(
            "未指名委派无法提交：当前会话没有所属项目。请显式填写 agent_id，或先把会话加入项目"
                .into(),
        ));
    }
    let cancel = ctx
        .cancel
        .as_ref()
        .ok_or_else(|| AppError::Internal("start_delegate 缺少父会话取消令牌".into()))?;
    super::router_slots::check_cancelled(cancel)?;
    crate::harness::channel::submit_private_delegation(ctx, task).await
}
