use super::*;
use crate::commands::channel_cmd::{ensure_project_router, ensure_project_router_for};
use crate::db::repo;

async fn fixture() -> SqlitePool {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::migrate!("./src/db/migrations")
        .run(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO projects (id, name) VALUES ('p', 'test'), ('empty', 'empty')")
        .execute(&pool)
        .await
        .unwrap();
    for id in [
        "member-model",
        "caller-model",
        "global-model",
        "project-model",
    ] {
        sqlx::query("INSERT INTO model_profiles (id, alias, provider, model, api_key_ref) VALUES (?, ?, 'mock', 'model', ?)")
            .bind(id).bind(id).bind(id).execute(&pool).await.unwrap();
    }
    for (id, profile) in [("member", "member-model"), ("caller", "caller-model")] {
        sqlx::query("INSERT INTO agents (id, name, provider, model, api_key_ref, model_profile_id) VALUES (?, ?, 'mock', 'm', ?, ?)")
            .bind(id).bind(id).bind(id).bind(profile).execute(&pool).await.unwrap();
    }
    sqlx::query("INSERT INTO project_agents (project_id, agent_id) VALUES ('p', 'member')")
        .execute(&pool)
        .await
        .unwrap();
    pool
}

#[tokio::test]
async fn priority_and_clearing_follow_current_sources_without_pinning_first_mirror() {
    let pool = fixture().await;
    let config = get(&pool, "p").await.unwrap();
    assert_eq!(config.source, "member");
    let router = ensure_project_router_for(&pool, "p", Some("caller"))
        .await
        .unwrap();
    assert_eq!(
        repo::agent::get_by_id(&pool, &router)
            .await
            .unwrap()
            .model_profile_id
            .as_deref(),
        Some("caller-model")
    );
    set_global(&pool, "\"global-model\"").await.unwrap();
    assert_eq!(get(&pool, "p").await.unwrap().source, "global");
    assert_eq!(
        ensure_project_router_for(&pool, "p", Some("caller"))
            .await
            .unwrap(),
        router
    );
    assert_eq!(
        repo::agent::get_by_id(&pool, &router)
            .await
            .unwrap()
            .model_profile_id
            .as_deref(),
        Some("global-model")
    );
    let explicit = set_project(&pool, "p", Some("project-model"))
        .await
        .unwrap();
    assert_eq!(explicit.source, "project");
    ensure_project_router_for(&pool, "p", Some("caller"))
        .await
        .unwrap();
    assert_eq!(
        repo::agent::get_by_id(&pool, &router)
            .await
            .unwrap()
            .model_profile_id
            .as_deref(),
        Some("project-model")
    );
    let inherited = set_project(&pool, "p", None).await.unwrap();
    assert_eq!(inherited.source, "global");
    set_global(&pool, "null").await.unwrap();
    ensure_project_router_for(&pool, "p", Some("caller"))
        .await
        .unwrap();
    assert_eq!(
        repo::agent::get_by_id(&pool, &router)
            .await
            .unwrap()
            .model_profile_id
            .as_deref(),
        Some("caller-model")
    );
    ensure_project_router(&pool, "p").await.unwrap();
    assert_eq!(
        repo::agent::get_by_id(&pool, &router)
            .await
            .unwrap()
            .model_profile_id
            .as_deref(),
        Some("member-model")
    );
}

/// 2026-11-25 生产实案：新项目频道首次启用，成员回退落到 `ORDER BY joined_at` 的
/// 第一个成员 = 401 坏 key 的 profile → Router 决策调用 120ms 内失败。自动回退两级
/// 必须跳过确定性坏档；瞬时档与显式配置不受影响。
#[tokio::test]
async fn auto_fallback_skips_deterministically_broken_profiles() {
    let pool = fixture().await;
    // 再加一个晚加入的成员，用健康档——坏档修好后仍按入组顺序回落到它
    sqlx::query("INSERT INTO model_profiles (id, alias, provider, model, api_key_ref) VALUES ('late-model', 'late-model', 'mock', 'model', 'late-model')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO agents (id, name, provider, model, api_key_ref, model_profile_id) VALUES ('late', 'late', 'mock', 'm', 'late', 'late-model')")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO project_agents (project_id, agent_id) VALUES ('p', 'late')")
        .execute(&pool).await.unwrap();
    // 成员回退按 joined_at 排序；显式拉开次序，保证「第一个成员」确定是坏档那个
    sqlx::query("UPDATE project_agents SET joined_at = '2026-01-01 00:00:00' WHERE project_id = 'p' AND agent_id = 'member'")
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE project_agents SET joined_at = '2026-06-01 00:00:00' WHERE project_id = 'p' AND agent_id = 'late'")
        .execute(&pool).await.unwrap();

    // auth（401）：确定性坏档 → 成员回退跳过第一个成员，落到晚加入的健康档
    sqlx::query("UPDATE model_profiles SET last_health = 'auth' WHERE id = 'member-model'")
        .execute(&pool).await.unwrap();
    let config = get(&pool, "p").await.unwrap();
    assert_eq!(config.source, "member");
    assert_eq!(config.effective_profile_id.as_deref(), Some("late-model"));

    // 发起 Agent 同样跳过坏档（preferred 坏 → 落成员回退）
    let config = resolve_on(&mut pool.acquire().await.unwrap(), "p", Some("member"))
        .await
        .unwrap();
    assert_eq!(config.source, "member");
    assert_eq!(config.effective_profile_id.as_deref(), Some("late-model"));

    // 瞬时档不跳：rate_limited / network / unknown / NULL 都照常可用
    for slug in ["rate_limited", "network", "unknown"] {
        sqlx::query("UPDATE model_profiles SET last_health = ? WHERE id = 'member-model'")
            .bind(slug).execute(&pool).await.unwrap();
        let config = resolve_on(&mut pool.acquire().await.unwrap(), "p", Some("member"))
            .await
            .unwrap();
        assert_eq!(config.source, "agent", "瞬时档 {slug} 不该被跳过");
    }

    // 确定性坏档全族逐个验证（防将来加档漏改）
    for slug in ["auth", "quota", "model_not_found"] {
        sqlx::query("UPDATE model_profiles SET last_health = ? WHERE id = 'member-model'")
            .bind(slug).execute(&pool).await.unwrap();
        let config = resolve_on(&mut pool.acquire().await.unwrap(), "p", Some("member"))
            .await
            .unwrap();
        assert_eq!(config.source, "member", "坏档 {slug} 应被跳过");
    }

    // 全部坏：如实报「无可用模型」，不乱挑一个
    sqlx::query("UPDATE model_profiles SET last_health = 'auth' WHERE id IN ('member-model', 'late-model')")
        .execute(&pool).await.unwrap();
    let config = resolve_on(&mut pool.acquire().await.unwrap(), "p", None)
        .await
        .unwrap();
    assert_eq!(config.source, "none");
    assert!(config.effective_profile_id.is_none());
    assert!(ensure_project_router(&pool, "p").await.is_err());
}

/// 用户亲手选的显式配置坏了也不静默换模型——如实报错，由用户决定。
#[tokio::test]
async fn explicit_project_or_global_config_is_never_swapped_silently() {
    let pool = fixture().await;
    sqlx::query("UPDATE model_profiles SET last_health = 'auth' WHERE id = 'project-model'")
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE model_profiles SET last_health = 'auth' WHERE id = 'global-model'")
        .execute(&pool).await.unwrap();
    set_project(&pool, "p", Some("project-model")).await.unwrap();
    let config = get(&pool, "p").await.unwrap();
    assert_eq!(config.effective_profile_id.as_deref(), Some("project-model"));

    set_global(&pool, "\"global-model\"").await.unwrap();
    set_project(&pool, "p", None).await.unwrap();
    let config = get(&pool, "p").await.unwrap();
    assert_eq!(config.source, "global");
    assert_eq!(config.effective_profile_id.as_deref(), Some("global-model"));
}

#[tokio::test]
async fn empty_project_is_configurable_but_has_no_fabricated_model() {
    let pool = fixture().await;
    let config = get(&pool, "empty").await.unwrap();
    assert_eq!(config.source, "none");
    assert!(config.effective_profile_id.is_none());
    assert!(ensure_project_router(&pool, "empty").await.is_err());
    set_project(&pool, "empty", Some("project-model"))
        .await
        .unwrap();
    assert!(ensure_project_router(&pool, "empty").await.is_ok());
}

#[tokio::test]
async fn invalid_profile_and_archive_reject_without_changing_saved_config() {
    let pool = fixture().await;
    set_global(&pool, "\"global-model\"").await.unwrap();
    set_project(&pool, "p", Some("project-model"))
        .await
        .unwrap();
    assert!(set_project(&pool, "p", Some("missing")).await.is_err());
    assert!(set_global(&pool, "\"missing\"").await.is_err());
    assert!(set_global(&pool, "123").await.is_err());
    assert_eq!(
        get(&pool, "p").await.unwrap().project_profile_id.as_deref(),
        Some("project-model")
    );
    assert_eq!(
        repo::preferences::get(&pool, GLOBAL_PROFILE_KEY)
            .await
            .unwrap()
            .as_deref(),
        Some("\"global-model\"")
    );
    sqlx::query("UPDATE projects SET archived = 1 WHERE id = 'p'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(set_project(&pool, "p", None).await.is_err());
}

#[tokio::test]
async fn explicit_project_reference_blocks_delete_but_stale_router_mirror_does_not() {
    let pool = fixture().await;
    set_global(&pool, "\"global-model\"").await.unwrap();
    let router = ensure_project_router(&pool, "p").await.unwrap();
    set_global(&pool, "null").await.unwrap();
    assert_eq!(
        repo::agent::get_by_id(&pool, &router)
            .await
            .unwrap()
            .model_profile_id
            .as_deref(),
        Some("global-model")
    );
    assert!(
        repo::model_profile::agents_referencing(&pool, "global-model")
            .await
            .unwrap()
            .is_empty()
    );
    set_project(&pool, "p", Some("project-model"))
        .await
        .unwrap();
    assert!(
        repo::model_profile::delete(&pool, "project-model")
            .await
            .is_err(),
        "FK also closes concurrent delete race"
    );
    sqlx::query("UPDATE agents SET fallback_profile_ids = '[\"global-model\"]' WHERE id = ?")
        .bind(&router)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        repo::model_profile::agents_referencing(&pool, "global-model")
            .await
            .unwrap()
            .len(),
        1,
        "explicit fallback still protects profile"
    );
}

#[test]
fn preference_clear_is_nullable_and_invalid_json_is_not_silently_accepted() {
    assert_eq!(parse_preference("null").unwrap(), None);
    assert_eq!(parse_preference("\"\"").unwrap(), None);
    assert_eq!(parse_preference("").unwrap(), None);
    assert_eq!(parse_preference("\"id\"").unwrap(), Some("id".into()));
    assert!(parse_preference("{}").is_err());
}
