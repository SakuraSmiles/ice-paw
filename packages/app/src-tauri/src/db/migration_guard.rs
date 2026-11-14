//! 启动迁移保护：先验证全部历史，再执行正常的向前迁移。
//!
//! 不覆盖未知 checksum，不删除缺席版本登记。历史 47 例外保留原登记，
//! 仅在校验值和实际列结构都匹配时将原迁移补入本次 SQLx 校验集；新库不执行它。
//! 检查与迁移共用 BEGIN IMMEDIATE 事务，避免检查后历史被另一连接改写。

use std::borrow::Cow;

use sqlx::migrate::{MigrateError, Migration, MigrationType, Migrator};
use sqlx::{SqliteConnection, SqlitePool};
use tracing::{info, warn};

use crate::error::{AppError, AppResult};

#[cfg(test)]
mod tests;

pub const NEWER_DATABASE_PREFIX: &str = "数据库版本过新：";
pub const HISTORY_MISMATCH_PREFIX: &str = "数据库迁移记录不兼容：";
pub const CHECK_FAILED_PREFIX: &str = "数据库迁移检查失败：";

// 来源：303acd9 新增，9b55f5f 删除；仅新增 nullable TEXT emoji 列。
// 原始字节作为证据保存在 migrations 目录外，避免对新库执行已退役迁移。
const RETIRED_47_SQL: &str = include_str!("migration_compat/47_agent_emoji.sql");

fn retired_47() -> Migration {
    Migration::new(
        47,
        Cow::Borrowed("agent emoji"),
        MigrationType::Simple,
        Cow::Borrowed(RETIRED_47_SQL),
        false,
    )
}

fn history_mismatch(detail: impl std::fmt::Display) -> AppError {
    AppError::Validation(format!("{HISTORY_MISMATCH_PREFIX}{detail}。迁移记录已保留，请使用匹配此数据库的安装包，或保留日志联系维护者核查。"))
}

fn check_failed(error: impl std::fmt::Display) -> AppError {
    AppError::Validation(format!(
        "{CHECK_FAILED_PREFIX}{error}。请根据具体错误检查数据库文件、目录权限和磁盘状态后重试。"
    ))
}

/// 唯一生产入口。失败时显式回滚，防止正常迁移前几步已成功、后续失败的半成品。
pub async fn run(pool: &SqlitePool, migrator: &Migrator) -> AppResult<()> {
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(check_failed)?;
    let result = async {
        let (checked, has_retired_47) = checked_migrator(&mut tx, migrator).await?;
        // Router retirement needs one data preparation step after the old schema
        // exists and before SQL 66 appends its cutover fact. Keep preparation,
        // schema migrations and registration inside this same checked transaction.
        if checked.iter().any(|m| m.version == 66) {
            let has_history: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_sqlx_migrations')",
            ).fetch_one(&mut *tx).await?;
            let already_upgraded = if has_history {
                sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=66 AND success=1)")
                    .fetch_one(&mut *tx).await?
            } else { false };
            if !already_upgraded {
                let prior = Migrator {
                    migrations: Cow::Owned(checked.iter().filter(|m| m.version < 66).cloned().collect()),
                    ..Migrator::DEFAULT
                };
                prior.run(&mut *tx).await?;
                let prepared = super::channel_router_migration::prepare_legacy_histories_on(&mut tx).await?;
                info!(target: "ice_paw.migrate", prepared,
                    "Router 升级已准备旧频道历史；切换记录将与模式变更一并提交");
            }
        }
        checked.run(&mut *tx).await?;
        Ok::<_, AppError>(has_retired_47)
    }
    .await;

    match result {
        Ok(has_retired_47) => {
            tx.commit().await.map_err(MigrateError::from)?;
            if has_retired_47 {
                info!(target: "ice_paw.migrate", version = 47,
                    "已验证历史迁移兼容：原始校验值与 emoji 列结构匹配，保留登记，未重放 SQL");
            }
            Ok(())
        }
        Err(error) => {
            if let Err(rollback_error) = tx.rollback().await {
                warn!(target: "ice_paw.migrate", %rollback_error, "迁移事务回滚失败");
            }
            warn!(target: "ice_paw.migrate", %error, "迁移保护阻止启动，未放宽历史校验");
            Err(error)
        }
    }
}

async fn checked_migrator(
    connection: &mut SqliteConnection,
    migrator: &Migrator,
) -> AppResult<(Migrator, bool)> {
    let table_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations')",
    )
    .fetch_one(&mut *connection)
    .await
    .map_err(check_failed)?;
    let mut migrations = migrator.iter().cloned().collect::<Vec<_>>();
    let mut has_retired_47 = false;
    if table_exists {
        let applied: Vec<(i64, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version",
        )
        .fetch_all(&mut *connection)
        .await
        .map_err(check_failed)?;
        let latest = migrations.iter().map(|m| m.version).max().unwrap_or(0);
        // 先识别新版库，避免低位 checksum 问题掩盖用户需要换回新版程序的事实。
        if let Some((version, _, _)) = applied.iter().find(|(version, _, _)| *version > latest) {
            return Err(AppError::Validation(format!(
                "{NEWER_DATABASE_PREFIX}数据库含迁移 {version}，当前程序最高支持 {latest}。请使用创建此数据库的版本或更新版本；迁移记录已保留。"
            )));
        }
        for (version, checksum, success) in applied {
            if success != 1 {
                return Err(history_mismatch(format!("迁移 {version} 标记为未完成")));
            }
            if let Some(expected) = migrations.iter().find(|m| m.version == version) {
                if checksum.as_slice() != expected.checksum.as_ref() {
                    // 事故 24 的污染 SQL 从未提交，没有可验证的旧 checksum；不能按编号豁免。
                    return Err(history_mismatch(format!(
                        "迁移 {version} 的校验值与当前安装包不一致"
                    )));
                }
                continue;
            }

            let legacy = retired_47();
            if version != legacy.version || checksum.as_slice() != legacy.checksum.as_ref() {
                return Err(history_mismatch(format!(
                    "迁移 {version} 不在当前安装包中，且不匹配已知历史例外"
                )));
            }
            let valid_column: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_xinfo('agents')
                 WHERE name = 'emoji' AND upper(type) = 'TEXT' AND \"notnull\" = 0
                   AND dflt_value IS NULL AND pk = 0 AND hidden = 0)",
            )
            .fetch_one(&mut *connection)
            .await
            .map_err(check_failed)?;
            if !valid_column {
                return Err(history_mismatch(
                    "历史迁移 47 的实际字段结构与已知版本不一致",
                ));
            }
            migrations.push(legacy);
            has_retired_47 = true;
        }
    }
    migrations.sort_by_key(|m| m.version);
    Ok((
        Migrator {
            migrations: Cow::Owned(migrations),
            ..Migrator::DEFAULT
        },
        has_retired_47,
    ))
}
