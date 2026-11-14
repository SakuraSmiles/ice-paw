//! 设置页和 Agent 工具共用的任务编辑事务。
//! 校验、计划计算、字段更新与读回全部成功才提交；编辑不写执行时间。

use sqlx::SqlitePool;

use crate::db::models::{ScheduledTaskRow, ScheduledTaskUpdate};
use crate::db::repo::task;
use crate::error::{AppError, AppResult};

use super::{next_run_after, parse_spec};

#[cfg(test)]
mod tests;

/// 创建或重新排程时使用：先验证语法，停用任务不安排下次执行。
pub(crate) fn first_next_run(kind: &str, data: &str, enabled: bool) -> AppResult<Option<String>> {
    let spec = parse_spec(kind, data)?;
    if !enabled {
        return Ok(None);
    }
    next_run_after(&spec, chrono::Local::now())
        .map(task::fmt_store)
        .map(Some)
        .ok_or_else(|| AppError::Validation(
            "任务无法保存：当前调度没有未来执行时间。请调整一次性时间或 cron 表达式；需要现在执行时使用「立即运行」。".into(),
        ))
}

/// 任务编辑唯一写入入口。BEGIN IMMEDIATE 保证部分更新基于锁内最新状态合并，
/// 调度器和另一次编辑只能看见完整的提交结果。
pub async fn update(pool: &SqlitePool, input: &ScheduledTaskUpdate) -> AppResult<ScheduledTaskRow> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .inspect_err(|error| {
            tracing::warn!(target: "ice_paw.scheduler", task_id = %input.id, %error,
            "任务配置保存未开始，无法取得数据库事务");
        })?;
    let result = async {
        let existing = task::get_by_id_on(&mut tx, &input.id)
            .await?
            .ok_or_else(|| AppError::NotFound {
                resource: "scheduled_task",
                id: input.id.clone(),
            })?;
        let mut candidate = existing.clone();
        macro_rules! merge {
            ($($field:ident),+ $(,)?) => {$(
                if let Some(value) = &input.$field {
                    candidate.$field = value.clone();
                }
            )+};
        }
        merge!(name, agent_id, schedule_kind, schedule_data, prompt, miss_policy, preauth);
        if let Some(enabled) = input.enabled {
            candidate.enabled = enabled;
        }
        if let Some(destination) = &input.deliver_to_conv_id {
            candidate.deliver_to_conv_id = destination.clone();
            if let Some(id) = destination {
                let exists: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?)",
                )
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
                if !exists {
                    return Err(AppError::Validation(
                        "任务无法保存：转发目标会话不存在，可能已被删除。请重新选择目标或清除转发。".into(),
                    ));
                }
            }
        }
        if candidate.name.trim().is_empty() {
            return Err(AppError::Validation("任务名称不能为空".into()));
        }
        if candidate.prompt.trim().is_empty() {
            return Err(AppError::Validation("任务提示词不能为空".into()));
        }
        let schedule_changed = candidate.schedule_kind != existing.schedule_kind
            || candidate.schedule_data != existing.schedule_data
            || candidate.enabled != existing.enabled;
        if schedule_changed {
            candidate.next_run = first_next_run(
                &candidate.schedule_kind,
                &candidate.schedule_data,
                candidate.enabled != 0,
            )?;
        } else if input.schedule_kind.is_some() || input.schedule_data.is_some() {
            // 表单提交未改的计划仍验证语法，但不把 interval 的下次执行向后推。
            parse_spec(&candidate.schedule_kind, &candidate.schedule_data)?;
        }
        task::save_edit_on(&mut tx, &candidate).await?;
        let saved = task::get_by_id_on(&mut tx, &input.id)
            .await?
            .ok_or_else(|| AppError::Internal("任务保存后读取失败，未提交本次修改".into()))?;
        Ok::<_, AppError>((saved, schedule_changed))
    }
    .await;

    match result {
        Ok((saved, schedule_changed)) => {
            tx.commit().await.inspect_err(|error| {
                tracing::error!(target: "ice_paw.scheduler", task_id = %input.id, %error,
                    "任务配置事务提交失败");
            })?;
            tracing::info!(target: "ice_paw.scheduler", task_id = %saved.id,
                schedule_changed, "任务配置已完整保存，上次运行时间保持不变");
            Ok(saved)
        }
        Err(error) => {
            let detail = crate::infra::strings::mask_credentials(&error.to_string());
            match tx.rollback().await {
                Ok(()) => tracing::warn!(target: "ice_paw.scheduler", task_id = %input.id,
                    error = %detail, "任务配置保存失败，事务已回滚"),
                Err(rollback_error) => {
                    tracing::error!(target: "ice_paw.scheduler", task_id = %input.id,
                    error = %detail, %rollback_error, "任务配置保存失败，回滚也发生错误")
                }
            }
            Err(error)
        }
    }
}
