//! 任务执行资格：同一任务只能有一个准备/执行/收尾流程，旧到期快照不重放。

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};

use sqlx::SqlitePool;

use crate::db::{models::ScheduledTaskRow, repo::task};
use crate::error::{AppError, AppResult};

#[derive(Clone, Default)]
pub(super) struct TaskRunClaims {
    active: Arc<Mutex<HashSet<String>>>,
}

/// 不能 Clone；所有权随执行 future 移动，正常返回、错误或取消都会释放。
struct TaskRunClaim {
    task_id: String,
    active: Arc<Mutex<HashSet<String>>>,
}

impl TaskRunClaims {
    fn try_claim(&self, task_id: &str) -> Option<TaskRunClaim> {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !active.insert(task_id.to_owned()) {
            return None;
        }
        Some(TaskRunClaim {
            task_id: task_id.to_owned(),
            active: self.active.clone(),
        })
    }
}

impl Drop for TaskRunClaim {
    fn drop(&mut self) {
        self.active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.task_id);
    }
}

pub(super) fn global() -> &'static TaskRunClaims {
    static CLAIMS: OnceLock<TaskRunClaims> = OnceLock::new();
    CLAIMS.get_or_init(TaskRunClaims::default)
}

#[derive(Clone)]
pub(super) enum Trigger {
    Manual,
    Scheduled { due_at: Option<String> },
    Boot { due_at: Option<String> },
}

impl Trigger {
    pub(super) fn scheduled(&self) -> bool {
        !matches!(self, Self::Manual)
    }

    fn still_due(&self, task: &ScheduledTaskRow, now: &str) -> bool {
        match self {
            Self::Manual => true,
            Self::Scheduled { due_at } | Self::Boot { due_at } => {
                task.enabled == 1
                    && task.next_run == *due_at
                    && task.next_run.as_deref().is_some_and(|next| next <= now)
            }
        }
    }
}

pub(super) struct ClaimedTask {
    pub(super) task: ScheduledTaskRow,
    pub(super) trigger: Trigger,
    _claim: TaskRunClaim,
}

pub(super) enum Admission {
    Ready(Box<ClaimedTask>),
    Busy,
    Skipped,
}

/// 先占用任务，再重读配置；不得用调用方的旧会话绑定或旧 enabled 状态起跑。
pub(super) async fn admit(
    pool: &SqlitePool,
    claims: &TaskRunClaims,
    task_id: &str,
    trigger: Trigger,
) -> AppResult<Admission> {
    let Some(claim) = claims.try_claim(task_id) else {
        return Ok(Admission::Busy);
    };
    let Some(current) = task::get_by_id(pool, task_id).await? else {
        return if trigger.scheduled() {
            Ok(Admission::Skipped)
        } else {
            Err(AppError::NotFound {
                resource: "scheduled_task",
                id: task_id.to_owned(),
            })
        };
    };
    if !trigger.still_due(&current, &task::utc_now_str()) {
        return Ok(Admission::Skipped);
    }
    Ok(Admission::Ready(Box::new(ClaimedTask {
        task: current,
        trigger,
        _claim: claim,
    })))
}

#[cfg(test)]
mod tests;
