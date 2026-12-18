//! Router 模型选择的单一真相源：项目 > 全局 > 发起 Agent > 可用项目成员。
//! 生成的 Router 行是可重建镜像，不是另一个用户配置来源。

use serde::Serialize;
use sqlx::{SqliteConnection, SqlitePool};

use crate::error::{AppError, AppResult};

pub(crate) const GLOBAL_PROFILE_KEY: &str = "router_model_profile_id";

#[derive(Debug, Clone, Serialize)]
pub struct ProjectRouterConfig {
    pub project_profile_id: Option<String>,
    pub global_profile_id: Option<String>,
    pub effective_profile_id: Option<String>,
    /// project | global | agent | member | none。无私聊发起者的设置页不会返回 agent。
    pub source: String,
}

pub(crate) fn parse_preference(raw: &str) -> AppResult<Option<String>> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let value: Option<String> = serde_json::from_str(raw).map_err(|_| {
        AppError::Validation(
            "Router 默认模型配置格式无效。请在通用设置中重新选择模型并保存。".into(),
        )
    })?;
    Ok(value
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty()))
}

async fn verify_profile(connection: &mut SqliteConnection, profile_id: &str) -> AppResult<()> {
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM model_profiles WHERE id = ?)")
            .bind(profile_id)
            .fetch_one(connection)
            .await?;
    if !exists {
        return Err(AppError::Validation(
            "Router 引用的模型配置已不存在，尚未改变配置。请重新选择现有模型后保存。".into(),
        ));
    }
    Ok(())
}

/// 自动回退（agent / member 两级）跳过的坏档：重试不会自愈的确定性配置故障。
///
/// 仅作用于「系统替用户挑」的两级——项目与全局显式配置是用户亲手选的，坏了也
/// 如实报错（静默换成别的模型 = 用户以为在用 A 实际在用 B）。瞬时档
/// （rate_limited / network）不跳：偶发抖动不该让默认模型漂移；NULL（从未调用）
/// 与 unknown 不跳：没有证据说它坏。
const UNHEALTHY_FOR_AUTO_FALLBACK: &[&str] = &["auth", "quota", "model_not_found"];

/// 自动回退两级的健康谓词 SQL（单一真相源 = [`UNHEALTHY_FOR_AUTO_FALLBACK`]；
/// sqlx 无法把切片 bind 进 `NOT IN (...)`，故在 Rust 侧拼接——值全部来自本模块常量，
/// 不含任何用户输入）。
fn auto_fallback_health_sql() -> String {
    let excluded = UNHEALTHY_FOR_AUTO_FALLBACK
        .iter()
        .map(|slug| format!("'{slug}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("(m.last_health IS NULL OR m.last_health NOT IN ({excluded}))")
}

pub(crate) async fn resolve_on(
    connection: &mut SqliteConnection,
    project_id: &str,
    preferred_agent_id: Option<&str>,
) -> AppResult<ProjectRouterConfig> {
    let project_profile_id: Option<String> =
        sqlx::query_scalar("SELECT router_model_profile_id FROM projects WHERE id = ?")
            .bind(project_id)
            .fetch_optional(&mut *connection)
            .await?
            .ok_or_else(|| AppError::NotFound {
                resource: "project",
                id: project_id.into(),
            })?;
    let global_raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM user_preferences WHERE key = ?")
            .bind(GLOBAL_PROFILE_KEY)
            .fetch_optional(&mut *connection)
            .await?;
    let global_profile_id = global_raw
        .as_deref()
        .map(parse_preference)
        .transpose()?
        .flatten();
    let (effective_profile_id, source) = if let Some(id) = &project_profile_id {
        verify_profile(connection, id).await?;
        (Some(id.clone()), "project")
    } else if let Some(id) = &global_profile_id {
        verify_profile(connection, id).await?;
        (Some(id.clone()), "global")
    } else {
        let healthy = auto_fallback_health_sql();
        let preferred: Option<String> = if let Some(agent_id) = preferred_agent_id {
            sqlx::query_scalar(&format!(
                "SELECT a.model_profile_id FROM agents a JOIN model_profiles m ON m.id = a.model_profile_id \
                 WHERE a.id = ? AND a.agent_kind = 'standard' AND {healthy}"
            ))
            .bind(agent_id)
            .fetch_optional(&mut *connection)
            .await?
        } else {
            None
        };
        if preferred.is_some() {
            (preferred, "agent")
        } else {
            let member: Option<String> = sqlx::query_scalar(&format!(
                "SELECT a.model_profile_id FROM project_agents p JOIN agents a ON a.id = p.agent_id \
                 JOIN model_profiles m ON m.id = a.model_profile_id \
                 WHERE p.project_id = ? AND a.agent_kind = 'standard' AND {healthy} \
                 ORDER BY p.joined_at, a.id LIMIT 1"
            ))
            .bind(project_id)
            .fetch_optional(&mut *connection)
            .await?;
            let source = if member.is_some() { "member" } else { "none" };
            (member, source)
        }
    };
    Ok(ProjectRouterConfig {
        project_profile_id,
        global_profile_id,
        effective_profile_id,
        source: source.into(),
    })
}

pub(crate) async fn get(pool: &SqlitePool, project_id: &str) -> AppResult<ProjectRouterConfig> {
    let mut tx = pool.begin().await?;
    let config = resolve_on(&mut tx, project_id, None).await?;
    tx.commit().await?;
    Ok(config)
}

pub(crate) async fn set_project(
    pool: &SqlitePool,
    project_id: &str,
    model_profile_id: Option<&str>,
) -> AppResult<ProjectRouterConfig> {
    let profile_id = model_profile_id.map(str::trim).filter(|id| !id.is_empty());
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(id) = profile_id {
        verify_profile(&mut tx, id).await?;
    }
    let changed = sqlx::query(
        "UPDATE projects SET router_model_profile_id = ? WHERE id = ? AND archived = 0",
    )
    .bind(profile_id)
    .bind(project_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed == 0 {
        return Err(AppError::Validation(
            "项目不存在或已归档，无法修改 Router 模型。请返回项目列表确认后重试。".into(),
        ));
    }
    let config = resolve_on(&mut tx, project_id, None).await?;
    sync_mirror_on(&mut tx, project_id, config.effective_profile_id.as_deref()).await?;
    tx.commit().await?;
    Ok(config)
}

/// 全局设置仅接受既有 profile 或清空；验证与写入在同一事务。
pub(crate) async fn set_global(pool: &SqlitePool, raw: &str) -> AppResult<()> {
    let profile_id = parse_preference(raw)?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(id) = &profile_id {
        verify_profile(&mut tx, id).await?;
    }
    sqlx::query("INSERT INTO user_preferences (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = datetime('now')")
        .bind(GLOBAL_PROFILE_KEY).bind(serde_json::to_string(&profile_id)?).execute(&mut *tx).await?;
    // 下次调度重新解析并更新镜像；不把在途解析中的行清成 legacy 路径。
    // 删除守卫忽略 router 主档镜像，仅真实项目/全局配置与显式降级链构成引用。
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn sync_mirror_on(
    connection: &mut SqliteConnection,
    project_id: &str,
    profile_id: Option<&str>,
) -> AppResult<()> {
    sqlx::query("UPDATE agents SET model_profile_id = ? WHERE agent_kind = 'router' AND id = (SELECT agent_id FROM channel_routers WHERE project_id = ?) AND model_profile_id IS NOT ?")
        .bind(profile_id).bind(project_id).bind(profile_id).execute(connection).await?;
    Ok(())
}

#[cfg(test)]
mod tests;
