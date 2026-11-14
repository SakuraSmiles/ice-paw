//! 定时任务数据层（migration 57）。
//!
//! next_run / 时间戳全部为本地时间字符串 'YYYY-MM-DD HH:MM:SS'——与
//! conversations 表惯例一致；due 判定用字符串字典序比较（同格式下等价时序）。

use serde::Serialize;
use sqlx::{FromRow, SqliteConnection, SqlitePool};

use crate::db::models::{
    ConversationRow, NewConversation, NewScheduledTask, ScheduledTaskRow, TaskRunRow,
};
use crate::error::{AppError, AppResult};

use super::conversation;

#[cfg(test)]
mod tests;

/// UTC 时间字符串（全 DB 惯例：UTC 存储，显示层 parseDbTime 转本地）。
pub fn utc_now_str() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 存库格式：本地时刻 → UTC 字符串（DB 惯例 UTC 存储；显示层转本地）。
/// 单一真相源（2026-10-26 地基审计批 Y 收敛——曾 task_cmd/scheduler 逐字复制 ×2）。
pub fn fmt_store(dt: chrono::DateTime<chrono::Local>) -> String {
    dt.with_timezone(&chrono::Utc)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

pub async fn create(
    pool: &SqlitePool,
    id: &str,
    new_task: &NewScheduledTask,
    next_run: Option<&str>,
) -> AppResult<ScheduledTaskRow> {
    let miss_policy = new_task.miss_policy.as_deref().unwrap_or("run_once");
    let preauth = new_task.preauth.as_deref().unwrap_or("none");
    let enabled = new_task.enabled.unwrap_or(1);
    sqlx::query(
        "INSERT INTO scheduled_tasks (id, name, agent_id, schedule_kind, schedule_data, prompt, miss_policy, deliver_to_conv_id, preauth, enabled, next_run)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(&new_task.name)
    .bind(&new_task.agent_id)
    .bind(&new_task.schedule_kind)
    .bind(&new_task.schedule_data)
    .bind(&new_task.prompt)
    .bind(miss_policy)
    .bind(&new_task.deliver_to_conv_id)
    .bind(preauth)
    .bind(enabled)
    .bind(next_run)
    .execute(pool)
    .await?;
    get_by_id(pool, id)
        .await?
        .ok_or_else(|| AppError::Internal("定时任务创建后读取失败".into()))
}

pub async fn get_by_id(pool: &SqlitePool, id: &str) -> AppResult<Option<ScheduledTaskRow>> {
    let mut connection = pool.acquire().await?;
    get_by_id_on(&mut connection, id).await
}

pub(crate) async fn get_by_id_on(
    connection: &mut SqliteConnection,
    id: &str,
) -> AppResult<Option<ScheduledTaskRow>> {
    Ok(
        sqlx::query_as::<_, ScheduledTaskRow>("SELECT * FROM scheduled_tasks WHERE id = ?")
            .bind(id)
            .fetch_optional(connection)
            .await?,
    )
}

/// 载体懒建与任务绑定必须原子化。多个触发源可以持有同一份旧快照，但
/// BEGIN IMMEDIATE 后总是重读最新绑定；创建失败/绑定失败均不留下孤立会话。
/// 本轮已接受的 Agent、名称及转发配置仍取 snapshot，避免执行期间混用配置。
pub async fn ensure_target_conversation(
    pool: &SqlitePool,
    snapshot: &ScheduledTaskRow,
) -> AppResult<ConversationRow> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let result = async {
        let (target_conv_id,): (Option<String>,) = sqlx::query_as(
            "SELECT target_conv_id FROM scheduled_tasks WHERE id = ?",
        )
        .bind(&snapshot.id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::NotFound {
            resource: "scheduled_task",
            id: snapshot.id.clone(),
        })?;
        if let Some(id) = target_conv_id {
            match conversation::get_by_id_on(&mut tx, &id).await {
                Ok(existing) => return Ok(existing),
                Err(AppError::NotFound { .. }) => {}
                Err(error) => return Err(error),
            }
        }

        let project_id = match &snapshot.deliver_to_conv_id {
            Some(id) => match conversation::get_by_id_on(&mut tx, id).await {
                Ok(destination) => destination.project_id,
                // 目标已删除时保留散落载体；实际投递仍由调度层报告失败。
                Err(AppError::NotFound { .. }) => None,
                Err(error) => return Err(error),
            },
            None => None,
        };
        let id = uuid::Uuid::new_v4().to_string();
        let created = conversation::create_on(
            &mut tx,
            &id,
            &NewConversation {
                agent_id: snapshot.agent_id.clone(),
                title: Some(snapshot.name.clone()),
                project_id,
                kind: Some("chat".into()),
                initiator_agent_id: None,
                parent_conversation_id: None,
                auto_approve: None,
            },
        )
        .await?;
        let affected = sqlx::query(
            "UPDATE scheduled_tasks SET target_conv_id = ?, updated_at = datetime('now') WHERE id = ?",
        )
        .bind(&id)
        .bind(&snapshot.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected != 1 {
            return Err(AppError::Internal(
                "定时任务载体绑定失败：任务记录未被更新".into(),
            ));
        }
        Ok(created)
    }
    .await;

    match result {
        Ok(conversation) => {
            tx.commit().await?;
            Ok(conversation)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error)
        }
    }
}

/// 全量任务（设置页列表；按 next_run 升序，NULL 排尾）。
pub async fn list(pool: &SqlitePool) -> AppResult<Vec<ScheduledTaskRow>> {
    let rows = sqlx::query_as::<_, ScheduledTaskRow>(
        "SELECT * FROM scheduled_tasks ORDER BY enabled DESC, next_run IS NULL, next_run ASC",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// due 扫描：启用且 next_run 非空且已到点（含错过的——boot 扫尾复用同查询）。
pub async fn due_tasks(pool: &SqlitePool, now: &str) -> AppResult<Vec<ScheduledTaskRow>> {
    let rows = sqlx::query_as::<_, ScheduledTaskRow>(
        "SELECT * FROM scheduled_tasks WHERE enabled = 1 AND next_run IS NOT NULL AND next_run <= ? ORDER BY next_run ASC",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// 已合并并校验的编辑快照。仅写配置与下次计划，保留载体、执行时间和历史。
/// 必须由 scheduler::editing 在事务中调用，禁止拆分字段和计划的提交。
pub(crate) async fn save_edit_on(
    connection: &mut SqliteConnection,
    candidate: &ScheduledTaskRow,
) -> AppResult<()> {
    let affected = sqlx::query(
        "UPDATE scheduled_tasks SET
            name = ?, agent_id = ?, schedule_kind = ?, schedule_data = ?, prompt = ?,
            miss_policy = ?, deliver_to_conv_id = ?, preauth = ?, enabled = ?, next_run = ?,
            updated_at = datetime('now')
         WHERE id = ?",
    )
    .bind(&candidate.name)
    .bind(&candidate.agent_id)
    .bind(&candidate.schedule_kind)
    .bind(&candidate.schedule_data)
    .bind(&candidate.prompt)
    .bind(&candidate.miss_policy)
    .bind(&candidate.deliver_to_conv_id)
    .bind(&candidate.preauth)
    .bind(candidate.enabled)
    .bind(&candidate.next_run)
    .bind(&candidate.id)
    .execute(connection)
    .await?
    .rows_affected();
    if affected != 1 {
        return Err(AppError::Internal(
            "任务配置未能写入，未提交本次修改".into(),
        ));
    }
    Ok(())
}

/// 调度簿记：next_run（None = 一次性完成/禁用）+ last_run_at。
pub async fn schedule_next(
    pool: &SqlitePool,
    id: &str,
    next_run: Option<&str>,
    enabled: Option<i32>,
) -> AppResult<()> {
    let next_run = next_run.map(str::to_string);
    sqlx::query(
        "UPDATE scheduled_tasks
         SET next_run = ?, last_run_at = datetime('now'),
             enabled = COALESCE(?, enabled), updated_at = datetime('now')
         WHERE id = ?",
    )
    .bind(&next_run)
    .bind(enabled)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// 只有本轮捕获的到期计划仍有效时才推进，避免覆盖用户运行期间的新计划。
/// `IS` 同时支持 NULL 比较；停用或已被其他触发源推进的任务返回 false。
pub async fn schedule_next_if_current(
    pool: &SqlitePool,
    snapshot: &ScheduledTaskRow,
    next_run: Option<&str>,
    enabled: Option<i32>,
) -> AppResult<bool> {
    let affected = sqlx::query(
        "UPDATE scheduled_tasks
         SET next_run = ?, last_run_at = datetime('now'),
             enabled = COALESCE(?, enabled), updated_at = datetime('now')
         WHERE id = ? AND enabled = 1 AND next_run IS ?",
    )
    .bind(next_run)
    .bind(enabled)
    .bind(&snapshot.id)
    .bind(&snapshot.next_run)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// 删除任务（执行记录随任务清；载体会话是用户数据，保留）。
pub async fn delete(pool: &SqlitePool, id: &str) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM task_runs WHERE task_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let affected = sqlx::query("DELETE FROM scheduled_tasks WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    if affected == 0 {
        return Err(AppError::NotFound {
            resource: "scheduled_task",
            id: id.to_string(),
        });
    }
    Ok(())
}

// =========================================================================
// 执行记录（task_runs）
// =========================================================================

pub async fn insert_run(
    pool: &SqlitePool,
    id: &str,
    task_id: &str,
    conv_id: &str,
) -> AppResult<()> {
    sqlx::query("INSERT INTO task_runs (id, task_id, conv_id, status) VALUES (?, ?, ?, 'running')")
        .bind(id)
        .bind(task_id)
        .bind(conv_id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn finish_run(
    pool: &SqlitePool,
    id: &str,
    status: &str,
    summary: Option<&str>,
    error: Option<&str>,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE task_runs SET status = ?, summary = ?, error = ?,
            finished_at = datetime('now') WHERE id = ?",
    )
    .bind(status)
    .bind(summary)
    .bind(error)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// 单任务执行历史（执行日志页）。
pub async fn list_runs(pool: &SqlitePool, task_id: &str, limit: i64) -> AppResult<Vec<TaskRunRow>> {
    let rows = sqlx::query_as::<_, TaskRunRow>(
        "SELECT * FROM task_runs WHERE task_id = ? ORDER BY started_at DESC, id DESC LIMIT ?",
    )
    .bind(task_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// 跨任务最近执行（侧栏快速入口）：JOIN 任务名。
#[derive(Debug, Clone, FromRow, Serialize)]
pub struct RecentRunView {
    pub run_id: String,
    pub task_id: String,
    pub task_name: String,
    pub status: String,
    pub summary: Option<String>,
    pub error: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

pub async fn recent_runs(pool: &SqlitePool, limit: i64) -> AppResult<Vec<RecentRunView>> {
    let rows = sqlx::query_as::<_, RecentRunView>(
        "SELECT r.id AS run_id, r.task_id, t.name AS task_name, r.status, r.summary, r.error,
                r.started_at, r.finished_at
         FROM task_runs r JOIN scheduled_tasks t ON t.id = r.task_id
         ORDER BY r.started_at DESC, r.id DESC LIMIT ?",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
