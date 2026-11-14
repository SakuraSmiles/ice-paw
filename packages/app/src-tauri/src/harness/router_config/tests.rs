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
