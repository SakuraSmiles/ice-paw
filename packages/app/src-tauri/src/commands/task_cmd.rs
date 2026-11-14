//! 定时任务命令（0.9.3）——设置页 CRUD / 手动触发 / 执行日志 / 档位预览。
//!
//! 执行路径（tick / boot 扫尾 / 手动触发）全在 `harness/scheduler.rs`——本文件
//! 只做用户手势侧出口；创建时校验并计算 next_run，编辑走共享事务，
//! 仅在计划或启用状态改变时重新排程。

use serde::Serialize;
use sqlx::SqlitePool;
use tauri::{AppHandle, State};
use uuid::Uuid;

use crate::db::models::{NewScheduledTask, ScheduledTaskRow, ScheduledTaskUpdate, TaskRunRow};
use crate::db::repo::task;
use crate::error::{AppError, AppResult};
use crate::harness::scheduler::{self, editing, parse_spec, preview_next_runs};

/// 会话存在性检查（get_by_id 返回 Err(NotFound) 表示不存在——区分 DB 错误）。
async fn conv_exists(pool: &SqlitePool, id: &str) -> AppResult<bool> {
    match crate::db::repo::conversation::get_by_id(pool, id).await {
        Ok(_) => Ok(true),
        Err(AppError::NotFound { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

/// 设置页列表视图：任务 + 最近一次执行（状态徽/摘要）。
#[derive(Debug, Serialize)]
pub struct TaskView {
    #[serde(flatten)]
    pub task: ScheduledTaskRow,
    pub last_run: Option<TaskRunRow>,
}

/// 侧栏快速入口视图：跨任务最近执行（含任务名）。
pub use crate::db::repo::task::RecentRunView;

#[tauri::command]
pub async fn list_scheduled_tasks(pool: State<'_, SqlitePool>) -> AppResult<Vec<TaskView>> {
    let tasks = task::list(&pool).await?;
    let mut views = Vec::with_capacity(tasks.len());
    for t in tasks {
        let last_run = task::list_runs(&pool, &t.id, 1).await?.into_iter().next();
        views.push(TaskView { task: t, last_run });
    }
    Ok(views)
}

#[tauri::command]
pub async fn create_scheduled_task(
    pool: State<'_, SqlitePool>,
    input: NewScheduledTask,
) -> AppResult<ScheduledTaskRow> {
    if input.name.trim().is_empty() {
        return Err(AppError::Internal("任务名称不能为空".into()));
    }
    if input.prompt.trim().is_empty() {
        return Err(AppError::Internal("任务提示词不能为空".into()));
    }
    // 转发目标须存在（错 id 拖到执行期才发现 = 假配置）
    if let Some(dst) = &input.deliver_to_conv_id {
        if !conv_exists(&pool, dst).await? {
            return Err(AppError::Internal(
                "转发目标会话不存在——请重新选择（会话可能已被删除）".into(),
            ));
        }
    }
    let enabled = input.enabled.unwrap_or(1) != 0;
    let next = editing::first_next_run(&input.schedule_kind, &input.schedule_data, enabled)?;
    let id = Uuid::new_v4().to_string();
    task::create(&pool, &id, &input, next.as_deref()).await
}

#[tauri::command]
pub async fn update_scheduled_task(
    pool: State<'_, SqlitePool>,
    input: ScheduledTaskUpdate,
) -> AppResult<ScheduledTaskRow> {
    editing::update(&pool, &input).await
}

#[tauri::command]
pub async fn delete_scheduled_task(pool: State<'_, SqlitePool>, id: String) -> AppResult<()> {
    task::delete(&pool, &id).await
}

/// 手动触发：同步确认任务已接受，实际回合在后台运行。
#[tauri::command]
pub async fn run_scheduled_task_now(
    app: AppHandle,
    pool: State<'_, SqlitePool>,
    id: String,
) -> AppResult<()> {
    scheduler::run_now(app, pool.inner().clone(), id).await
}

#[tauri::command]
pub async fn list_task_runs(
    pool: State<'_, SqlitePool>,
    task_id: String,
    limit: Option<i64>,
) -> AppResult<Vec<TaskRunRow>> {
    task::list_runs(&pool, &task_id, limit.unwrap_or(50).clamp(1, 200)).await
}

/// 侧栏快速入口：跨任务最近执行（含任务名）。
#[tauri::command]
pub async fn list_recent_task_runs(
    pool: State<'_, SqlitePool>,
    limit: Option<i64>,
) -> AppResult<Vec<RecentRunView>> {
    task::recent_runs(&pool, limit.unwrap_or(3).clamp(1, 10)).await
}

/// 档位预览（表单实时显示未来运行时点——cron 逃生舱防写错）。
#[tauri::command]
pub async fn preview_schedule(kind: String, data: String) -> AppResult<Vec<String>> {
    let spec = parse_spec(&kind, &data)?;
    Ok(preview_next_runs(&spec, 3))
}
