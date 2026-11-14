//! 频道命令层——幂等建频道、读取成员视图与设置项目 Router 模型。
//! 所有活频道统一经 Router 调度；历史统筹角色和选举事件仅供回看。

use serde::Serialize;
use sqlx::SqlitePool;
use tauri::State;

use crate::db::models::{Conversation, ConversationRow};
use crate::db::repo::{self};
use crate::error::{AppError, AppResult};

/// 频道成员档案（前端成员列表 / @ 弹层候选共用）。
#[derive(Debug, Serialize)]
pub struct ChannelMemberInfo {
    pub agent_id: String,
    pub name: String,
    /// 历史角色原样保留，不决定频道调度行为。
    pub role: String,
}

/// 频道视图：频道行（可能已归档）+ 成员；旧治理字段仅保留协议兼容。
#[derive(Debug, Serialize)]
pub struct ChannelView {
    pub channel: Option<Conversation>,
    pub members: Vec<ChannelMemberInfo>,
    pub coordinator_agent_id: Option<String>,
    /// 旧统筹治理已退役，恒为 false。
    pub coordinator_appointed: bool,
    /// 活频道统一开启；归档频道保留历史记录值。
    pub router_mode: bool,
}

async fn build_view(pool: &SqlitePool, conv: Option<Conversation>) -> AppResult<ChannelView> {
    let Some(conv) = conv else {
        return Ok(ChannelView {
            channel: None,
            members: Vec::new(),
            coordinator_agent_id: None,
            coordinator_appointed: false,
            router_mode: false,
        });
    };
    let Some(pid) = conv.project_id.clone() else {
        return Err(AppError::Validation(
            "频道未挂载项目（数据异常）——请反馈问题".into(),
        ));
    };
    let profiles = repo::project::list_member_profiles(pool, &pid).await?;
    let router_mode = conv.router_mode;
    Ok(ChannelView {
        members: profiles
            .into_iter()
            .map(|m| ChannelMemberInfo {
                agent_id: m.agent_id,
                name: m.name,
                role: m.role,
            })
            .collect(),
        channel: Some(conv),
        coordinator_agent_id: None,
        coordinator_appointed: false,
        router_mode,
    })
}

// =========================================================================
// 项目级 Router 实体与模型引用
// =========================================================================

/// 幂等确保项目 Router；创建和关联同事务。每次读取当前模型配置，
/// 按项目显式引用、全局默认、发起 Agent、可用项目成员的顺序解析，
/// 内部 Agent 行只作镜像，不会固定住第一次使用的模型。
#[cfg(test)]
pub(crate) async fn ensure_project_router(
    pool: &SqlitePool,
    project_id: &str,
) -> AppResult<String> {
    ensure_project_router_for(pool, project_id, None).await
}

pub(crate) async fn ensure_project_router_for(
    pool: &SqlitePool,
    project_id: &str,
    preferred_agent_id: Option<&str>,
) -> AppResult<String> {
    // 快读保留；真正创建在单一写事务内重读，两个入口不能各造一个孤儿 Router。
    let existing: Option<String> =
        sqlx::query_scalar("SELECT agent_id FROM channel_routers WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    if let Some(id) = existing {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let config =
            crate::harness::router_config::resolve_on(&mut tx, project_id, preferred_agent_id)
                .await?;
        let profile = config.effective_profile_id.ok_or_else(|| AppError::Validation(
            "Router 尚无可用模型。请在项目设置或通用设置中选择 Router 模型，或为项目成员配置模型。".into(),
        ))?;
        crate::harness::router_config::sync_mirror_on(&mut tx, project_id, Some(&profile)).await?;
        tx.commit().await?;
        return Ok(id);
    }
    let router_id = uuid::Uuid::new_v4().to_string();
    let config_dir = crate::db::agent_config::managed_dir(pool, &router_id).await?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let config =
        crate::harness::router_config::resolve_on(&mut tx, project_id, preferred_agent_id).await?;
    let profile_id = config.effective_profile_id.ok_or_else(|| {
        AppError::Validation(
            "Router 尚无可用模型。请在项目设置或通用设置中选择 Router 模型，或为项目成员配置模型。"
                .into(),
        )
    })?;
    let existing: Option<String> =
        sqlx::query_scalar("SELECT agent_id FROM channel_routers WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(id) = existing {
        crate::harness::router_config::sync_mirror_on(&mut tx, project_id, Some(&profile_id))
            .await?;
        tx.commit().await?;
        return Ok(id);
    }
    let project_name: String = sqlx::query_scalar("SELECT name FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| AppError::NotFound {
            resource: "project",
            id: project_id.into(),
        })?;
    crate::db::agent_config::ensure_available(&mut tx, &router_id, &config_dir).await?;
    sqlx::query(
        "INSERT INTO agents (id, name, provider, model, api_key_ref, model_profile_id, agent_kind, config_dir) \
         VALUES (?, ?, '', '', ?, ?, 'router', ?)",
    ).bind(&router_id).bind(format!("调度·{project_name}")).bind(&router_id)
        .bind(profile_id).bind(config_dir.to_string_lossy().as_ref()).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO channel_routers (project_id, agent_id) VALUES (?, ?)")
        .bind(project_id)
        .bind(&router_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    tracing::info!(
        target: "ice_paw.router",
        project = %project_id,
        router_agent = %router_id,
        "项目 Router 实体创建（调度中枢）"
    );
    Ok(router_id)
}

#[tauri::command]
pub async fn get_project_router_config(
    pool: State<'_, SqlitePool>,
    project_id: String,
) -> AppResult<crate::harness::router_config::ProjectRouterConfig> {
    crate::harness::router_config::get(pool.inner(), &project_id).await
}

#[tauri::command]
pub async fn set_project_router_model_profile(
    pool: State<'_, SqlitePool>,
    project_id: String,
    model_profile_id: Option<String>,
) -> AppResult<crate::harness::router_config::ProjectRouterConfig> {
    crate::harness::router_config::set_project(
        pool.inner(),
        &project_id,
        model_profile_id.as_deref(),
    )
    .await
}

/// 幂等确保项目频道存在的核心（懒建命令入口与「成员就位即自动建」共用）。
/// Ok(None) = 项目还没有成员——语义由调用方定：手动入口报人话、自动路径跳过
/// （空项目不产生空频道会话是 C1 的原始设计意图，自动建不翻案）。agent_id
/// 仅为 FK 占位，取最早加入的成员，不授予统筹角色。标题 = 项目名本体：频道身份
/// 由头部 tag 徽章呈现；存量「 · 频道」后缀已由 migration 55 剥除）。
pub(crate) async fn ensure_channel_row(
    pool: &SqlitePool,
    project_id: &str,
) -> AppResult<Option<ConversationRow>> {
    let proj = repo::project::get_by_id(pool, project_id).await?;
    let members = repo::project::list_member_profiles(pool, project_id).await?;
    if members.is_empty() {
        return Ok(None);
    }
    let projection = members
        .first()
        .map(|m| m.agent_id.clone())
        .unwrap_or_default();
    let conv =
        repo::conversation::ensure_channel(pool, project_id, &proj.name, &projection).await?;
    Ok(Some(conv))
}

/// 成员就位即自动建频道（2026-09-16 拍板，取代侧栏纯懒建）：添加成员/全量
/// 替换成员/带初始成员建项目等成员写路径后的 best-effort ensure——幂等（已
/// 存在零动作）、空成员项目跳过、失败仅 warn 不阻塞成员写入（侧栏「开启
/// 频道」入口保留为兜底）。boot 存量补建同源。
pub(crate) async fn ensure_channel_auto(pool: &SqlitePool, project_id: &str) {
    if let Err(e) = ensure_channel_row(pool, project_id).await {
        tracing::warn!(
            target: "ice_paw.channel",
            "成员就位自动建频道失败（不阻塞成员写入，侧栏入口可手动开启）: {e}"
        );
    }
}

/// 幂等确保项目频道存在（侧栏入口懒建兜底；新项目成员写路径已自动建——
/// ensure_channel_auto，此命令主要服务存量与异常路径）。
#[tauri::command]
pub async fn ensure_channel(
    pool: State<'_, SqlitePool>,
    project_id: String,
) -> AppResult<ChannelView> {
    let pool = pool.inner();
    match ensure_channel_row(pool, &project_id).await? {
        Some(conv) => build_view(pool, Some(conv.into())).await,
        None => {
            let proj = repo::project::get_by_id(pool, &project_id).await?;
            Err(AppError::Validation(format!(
                "项目「{}」还没有成员，无法开启频道——先在项目设置里添加成员",
                proj.name
            )))
        }
    }
}

/// 频道视图（含归档频道——前端归档入口只读展示用）。
#[tauri::command]
pub async fn get_channel(
    pool: State<'_, SqlitePool>,
    project_id: String,
) -> AppResult<ChannelView> {
    let pool = pool.inner();
    let conv = repo::conversation::active_channel_for_project(pool, &project_id).await?;
    match conv {
        Some(c) => build_view(pool, Some(c.into())).await,
        // 活频道不存在 → 查归档频道（归档入口展示）；两者皆无 = 未开启
        None => {
            let archived =
                repo::conversation::archived_channel_for_project(pool, &project_id).await?;
            build_view(pool, archived.map(Into::into)).await
        }
    }
}

// =========================================================================
// 单元测试（in-memory SQLite）——成员就位即自动建（2026-09-16）的幂等 /
// 空成员跳过 / 成员占位不产生治理语义
// =========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::models::{NewAgent, NewProject};
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use std::str::FromStr;

    async fn test_pool() -> SqlitePool {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .expect("valid sqlite url")
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .expect("connect in-memory sqlite");
        sqlx::migrate!("./src/db/migrations")
            .run(&pool)
            .await
            .expect("migrate");
        pool
    }

    async fn seed_project(pool: &SqlitePool, id: &str) {
        repo::project::create(
            pool,
            &NewProject {
                name: format!("项目-{id}"),
                description: None,
                icon: None,
                workspace_path: None,
                theme_color: None,
                avatar: None,
                agent_ids: vec![],
            },
            id,
        )
        .await
        .expect("seed project");
    }

    async fn seed_agent(pool: &SqlitePool, id: &str) {
        repo::agent::create(
            pool,
            &NewAgent {
                id: id.into(),
                name: format!("成员-{id}"),
                provider: "mock".into(),
                model: "mock-model".into(),
                system_prompt: String::new(),
                api_key: String::new(),
                base_url: None,
                temperature: 0.7,
                max_tokens: 1024,
                extra_params: None,
                sort_order: 0,
                cache_prompt: true,
                max_history_messages: None,
                context_window: None,
                enabled_tools: None,
                supports_vision: false,
                workspace_path: None,
                avatar: None,
                model_profile_id: None,
                fallback_profile_ids: None,
                agent_kind: None,
            },
            id,
            "test-slot",
        )
        .await
        .expect("seed agent");
    }

    #[tokio::test]
    async fn ensure_row_skips_memberless_project() {
        let pool = test_pool().await;
        seed_project(&pool, "p1").await;
        // 空项目：None + 不产生频道行（空项目不产生空频道会话）
        let out = ensure_channel_row(&pool, "p1").await.unwrap();
        assert!(out.is_none());
        assert!(repo::conversation::active_channel_for_project(&pool, "p1")
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn ensure_row_ignores_historical_coordinator_role_and_upgrades_old_mode_once() {
        let pool = test_pool().await;
        seed_project(&pool, "p1").await;
        seed_agent(&pool, "a1").await;
        seed_agent(&pool, "a2").await;
        repo::project::add_agent(&pool, "p1", "a1", "member")
            .await
            .unwrap();
        repo::project::add_agent(&pool, "p1", "a2", "coordinator")
            .await
            .unwrap();

        sqlx::query("UPDATE project_agents SET joined_at = CASE agent_id WHEN 'a1' THEN '2000-01-01' ELSE '2000-01-02' END WHERE project_id = 'p1'")
            .execute(&pool).await.unwrap();
        // First member supplies the FK; a historical coordinator has no priority.
        let conv = ensure_channel_row(&pool, "p1")
            .await
            .unwrap()
            .expect("channel row");
        assert_eq!(conv.kind, "channel");
        assert_eq!(conv.title, "项目-p1");
        assert_eq!(conv.agent_id, "a1");
        assert_eq!(conv.project_id.as_deref(), Some("p1"));
        assert_eq!(
            conv.router_mode, 1,
            "新频道默认使用 Router，创建不要求现有模型"
        );

        // 幂等：二次调用返回既有行（同 id，不重复建）
        let again = ensure_channel_row(&pool, "p1")
            .await
            .unwrap()
            .expect("channel row");
        assert_eq!(again.id, conv.id);

        // Simulate an imported old-mode row with immutable historical facts.
        sqlx::query("INSERT INTO messages (id,conversation_id,role,content) VALUES ('old-user',?,'user','历史消息')")
            .bind(&conv.id).execute(&pool).await.unwrap();
        repo::session_event::append(
            &pool,
            &conv.id,
            "user_message",
            "user",
            Some("old-user"),
            Some("old-user"),
            r#"{"v":2,"content":"历史消息","blocks":[]}"#,
        )
        .await
        .unwrap();
        repo::session_event::append(
            &pool,
            &conv.id,
            "channel_coordinator",
            "agent:a2",
            Some("old-election"),
            None,
            r#"{"v":1,"action":"appointed","agent_id":"a2"}"#,
        )
        .await
        .unwrap();
        let before = repo::session_event::list_by_session(&pool, &conv.id, None)
            .await
            .unwrap();
        sqlx::query("UPDATE conversations SET router_mode = 0 WHERE id = ?")
            .bind(&conv.id)
            .execute(&pool)
            .await
            .unwrap();

        // Runtime ensure upgrades with one boundary fact, then becomes read-only.
        ensure_channel_auto(&pool, "p1").await;
        let third = ensure_channel_row(&pool, "p1")
            .await
            .unwrap()
            .expect("channel row");
        assert_eq!(third.id, conv.id);
        assert_eq!(third.router_mode, 1);
        let after = repo::session_event::list_by_session(&pool, &conv.id, None)
            .await
            .unwrap();
        assert_eq!(after.len(), before.len() + 1);
        assert_eq!(after.last().unwrap().kind, "channel_router_migrated");
        for (old, retained) in before.iter().zip(after.iter()) {
            assert_eq!(
                (&old.id, old.seq, &old.kind, &old.payload),
                (
                    &retained.id,
                    retained.seq,
                    &retained.kind,
                    &retained.payload
                )
            );
        }
        let view = build_view(&pool, Some(third.into())).await.unwrap();
        assert_eq!(view.coordinator_agent_id, None);
        assert!(!view.coordinator_appointed);
        assert!(view.router_mode);
        assert_eq!(
            view.members
                .iter()
                .find(|m| m.agent_id == "a2")
                .unwrap()
                .role,
            "coordinator",
            "historical role data is preserved but has no routing authority"
        );
        sqlx::query("CREATE TRIGGER reject_repeat_channel_update BEFORE UPDATE ON conversations BEGIN SELECT RAISE(ABORT, 'unexpected repeated update'); END")
            .execute(&pool).await.unwrap();
        assert!(ensure_channel_row(&pool, "p1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn ensure_old_channel_propagates_audit_failure_without_enabling_or_replaying() {
        let pool = test_pool().await;
        seed_project(&pool, "p1").await;
        seed_agent(&pool, "a1").await;
        repo::project::add_agent(&pool, "p1", "a1", "member")
            .await
            .unwrap();
        let channel = ensure_channel_row(&pool, "p1").await.unwrap().unwrap();
        sqlx::query("UPDATE conversations SET router_mode = 0 WHERE id = ?")
            .bind(&channel.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("CREATE TRIGGER reject_router_upgrade BEFORE INSERT ON session_events WHEN NEW.kind = 'channel_router_migrated' BEGIN SELECT RAISE(ABORT, 'injected audit failure'); END")
            .execute(&pool).await.unwrap();
        assert!(ensure_channel_row(&pool, "p1").await.is_err());
        assert_eq!(
            repo::conversation::get_by_id(&pool, &channel.id)
                .await
                .unwrap()
                .router_mode,
            0
        );
        assert!(
            repo::session_event::list_by_session(&pool, &channel.id, None)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn concurrent_old_channel_ensure_appends_one_upgrade_boundary() {
        let pool = test_pool().await;
        seed_project(&pool, "p1").await;
        seed_agent(&pool, "a1").await;
        repo::project::add_agent(&pool, "p1", "a1", "member")
            .await
            .unwrap();
        let channel = ensure_channel_row(&pool, "p1").await.unwrap().unwrap();
        sqlx::query("UPDATE conversations SET router_mode = 0 WHERE id = ?")
            .bind(&channel.id)
            .execute(&pool)
            .await
            .unwrap();
        let (first, second) = tokio::join!(
            ensure_channel_row(&pool, "p1"),
            ensure_channel_row(&pool, "p1")
        );
        let first = first.unwrap().unwrap();
        let second = second.unwrap().unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!((first.router_mode, second.router_mode), (1, 1));
        let events = repo::session_event::list_by_session(&pool, &channel.id, None)
            .await
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "channel_router_migrated");
    }

    #[tokio::test]
    async fn ensure_auto_creates_on_first_member() {
        let pool = test_pool().await;
        seed_project(&pool, "p1").await;
        seed_agent(&pool, "a1").await;
        // 首个成员落位 → 自动建（投影回落唯一成员=joined_at 最早）
        ensure_channel_auto(&pool, "p1").await;
        assert!(
            repo::conversation::active_channel_for_project(&pool, "p1")
                .await
                .unwrap()
                .is_none(),
            "无成员时 auto 不建"
        );
        repo::project::add_agent(&pool, "p1", "a1", "member")
            .await
            .unwrap();
        ensure_channel_auto(&pool, "p1").await;
        let conv = repo::conversation::active_channel_for_project(&pool, "p1")
            .await
            .unwrap()
            .expect("成员就位后频道已建");
        assert_eq!(conv.agent_id, "a1");
        assert_eq!(conv.router_mode, 1);
    }

    #[tokio::test]
    async fn concurrent_channel_ensure_returns_one_new_router_channel() {
        let pool = test_pool().await;
        seed_project(&pool, "p1").await;
        seed_agent(&pool, "a1").await;
        repo::project::add_agent(&pool, "p1", "a1", "member")
            .await
            .unwrap();
        let (a, b) = tokio::join!(
            ensure_channel_row(&pool, "p1"),
            ensure_channel_row(&pool, "p1")
        );
        let a = a.unwrap().unwrap();
        let b = b.unwrap().unwrap();
        assert_eq!(a.id, b.id);
        assert_eq!(a.router_mode, 1);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM conversations WHERE project_id='p1' AND kind='channel'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
    }

    /// 批 P3-1：router 实体幂等创建——两连建同 id、kind='router'、模型引用取
    /// 成员 profile；空成员/无 profile 成员如实拒绝。
    #[tokio::test]
    async fn ensure_project_router_idempotent_with_member_profile() {
        let pool = test_pool().await;
        seed_project(&pool, "p1").await;
        seed_agent(&pool, "a1").await;
        // a1 挂进项目 + 给它一个 profile 引用（好默认来源）
        sqlx::query(
            "INSERT INTO project_agents (project_id, agent_id, role) VALUES ('p1', 'a1', 'member')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO model_profiles (id, alias, provider, model, api_key_ref) VALUES ('mp-1', '默认', 'mock', 'm', 'mp-1')")
            .execute(&pool).await.unwrap();
        repo::agent::update(
            &pool,
            "a1",
            &repo::agent::AgentRepoUpdate {
                model_profile_id: Some(Some("mp-1".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let r1 = ensure_project_router(&pool, "p1").await.expect("首次创建");
        let r2 = ensure_project_router(&pool, "p1").await.expect("二次幂等");
        assert_eq!(r1, r2, "幂等：同 id");
        let row = repo::agent::get_by_id(&pool, &r1).await.unwrap();
        assert_eq!(row.agent_kind, "router");
        assert_eq!(row.model_profile_id.as_deref(), Some("mp-1"));
        // P1-1 过滤收口的回归面：router 不进委派候选集
        let dispatchable =
            crate::harness::mcp::delegate::resolve_dispatchable(&pool, Some("p1"), "a1")
                .await
                .unwrap();
        assert!(
            dispatchable.iter().all(|d| d.id != r1),
            "router 不进可调度集合"
        );
    }
}
