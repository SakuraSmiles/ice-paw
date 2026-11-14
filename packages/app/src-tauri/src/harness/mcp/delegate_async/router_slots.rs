//! Project-wide execution slots shared by Router and explicit async delegation.
//! A permit belongs to the running child, never to the caller's completion receiver.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::infra::cancel::CancellationToken;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::{AppError, AppResult};

const PROJECT_CONCURRENCY: usize = 3;

fn project_semaphore(project_id: &str) -> Arc<Semaphore> {
    static SLOTS: OnceLock<Mutex<HashMap<String, Weak<Semaphore>>>> = OnceLock::new();
    let mut slots = SLOTS.get_or_init(Mutex::default).lock().unwrap();
    slots.retain(|_, value| value.strong_count() > 0);
    if let Some(existing) = slots.get(project_id).and_then(Weak::upgrade) {
        return existing;
    }
    let semaphore = Arc::new(Semaphore::new(PROJECT_CONCURRENCY));
    slots.insert(project_id.to_string(), Arc::downgrade(&semaphore));
    semaphore
}

pub(crate) fn check_cancelled(cancel: &CancellationToken) -> AppResult<()> {
    if cancel.is_cancelled() {
        Err(AppError::Validation(
            "任务启动已取消：尚未启动子任务。需要继续时请重新发送任务".into(),
        ))
    } else {
        Ok(())
    }
}

/// Queue before authorization, so queued work does not open approval cards early.
pub(crate) async fn acquire(
    project_id: Option<&str>,
    cancel: &CancellationToken,
) -> AppResult<Option<OwnedSemaphorePermit>> {
    check_cancelled(cancel)?;
    let Some(project_id) = project_id else {
        return Ok(None);
    };
    let semaphore = project_semaphore(project_id);
    let pending = semaphore.acquire_owned();
    tokio::pin!(pending);
    let mut cancellation_check = tokio::time::interval(std::time::Duration::from_millis(50));
    loop {
        tokio::select! {
            biased;
            _ = cancellation_check.tick() => check_cancelled(cancel)?,
            permit = &mut pending => {
                let permit = permit.map_err(|_| AppError::Internal("项目任务队列已关闭".into()))?;
                check_cancelled(cancel)?;
                return Ok(Some(permit));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn project_capacity_is_shared_and_cancelled_waiter_consumes_no_slot() {
        let project = uuid::Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        let first = acquire(Some(&project), &cancel).await.unwrap();
        let second = acquire(Some(&project), &cancel).await.unwrap();
        let third = acquire(Some(&project), &cancel).await.unwrap();
        let waiting_cancel = CancellationToken::new();
        let waiting = acquire(Some(&project), &waiting_cancel);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        waiting_cancel.cancel();
        assert!(waiting.await.is_err());
        drop(first);
        let next = acquire(Some(&project), &cancel).await.unwrap();
        assert_eq!(project_semaphore(&project).available_permits(), 0);
        drop((second, third, next));
    }

    #[tokio::test]
    async fn projects_have_independent_capacity_and_no_project_still_checks_cancel() {
        let a = uuid::Uuid::new_v4().to_string();
        let b = uuid::Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        let permits = [
            acquire(Some(&a), &cancel).await.unwrap(),
            acquire(Some(&a), &cancel).await.unwrap(),
            acquire(Some(&a), &cancel).await.unwrap(),
        ];
        let other = acquire(Some(&b), &cancel).await.unwrap();
        assert!(other.is_some());
        cancel.cancel();
        assert!(acquire(None, &cancel).await.is_err());
        drop(permits);
    }
}
