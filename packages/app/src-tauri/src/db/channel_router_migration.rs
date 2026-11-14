//! Atomic repair for a legacy channel encountered after the one-time SQL upgrade.
//! Callers must hold a write transaction. The appended event is both the audit
//! fact and the no-replay boundary; the mode bit alone is never sufficient.

use sqlx::SqliteConnection;

use crate::db::repo::session_event;
use crate::error::AppResult;
use crate::harness::event_log::{kind, ChannelRouterMigratedPayload};

#[cfg(test)]
mod tests;

/// SQL 66 must not make a previously eventless channel ineligible for the normal
/// legacy backfill. Complete that existing synthesis before appending the first
/// real upgrade fact. Never rebuild or reorder an already populated event log.
pub(crate) async fn prepare_legacy_histories_on(
    connection: &mut SqliteConnection,
) -> AppResult<usize> {
    let channels: Vec<String> = sqlx::query_scalar(
        "SELECT c.id FROM conversations c WHERE c.kind = 'channel' AND c.router_mode = 0 \
         AND NOT EXISTS (SELECT 1 FROM session_events e WHERE e.session_id = c.id) \
         AND EXISTS (SELECT 1 FROM messages m WHERE m.conversation_id = c.id) ORDER BY c.rowid",
    )
    .fetch_all(&mut *connection)
    .await?;
    for id in &channels {
        prepare_channel_history_on(connection, id).await?;
    }
    Ok(channels.len())
}

async fn prepare_channel_history_on(
    connection: &mut SqliteConnection,
    conversation_id: &str,
) -> AppResult<()> {
    let has_events: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM session_events WHERE session_id = ?)")
            .bind(conversation_id)
            .fetch_one(&mut *connection)
            .await?;
    if has_events {
        return Ok(());
    }
    let rows = crate::db::repo::message::list_all_by_rowid_on(connection, conversation_id).await?;
    let (events, _) = crate::harness::backfill::synthesize_events(&rows);
    for event in events {
        sqlx::query(
            "INSERT INTO session_events (session_id,seq,kind,actor,turn_id,message_id,payload,created_at) \
             VALUES (?,(SELECT COALESCE(MAX(seq),0)+1 FROM session_events WHERE session_id=?),?,?,?,?,?,?)",
        ).bind(conversation_id).bind(conversation_id).bind(event.kind)
            .bind(session_event::BACKFILL_ACTOR).bind(event.turn_id).bind(event.message_id)
            .bind(event.payload).bind(event.created_at).execute(&mut *connection).await?;
    }
    Ok(())
}

pub(crate) async fn upgrade_channel_on(
    connection: &mut SqliteConnection,
    conversation_id: &str,
) -> AppResult<bool> {
    let legacy: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT project_id FROM conversations WHERE id = ? AND kind = 'channel' AND router_mode = 0",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *connection)
    .await?;
    let Some((project_id,)) = legacy else {
        return Ok(false);
    };
    prepare_channel_history_on(connection, conversation_id).await?;
    let last_user: Option<(String, i64)> = sqlx::query_as(
        "SELECT id, rowid FROM messages WHERE conversation_id = ? AND role = 'user' ORDER BY rowid DESC LIMIT 1",
    )
    .bind(conversation_id)
    .fetch_optional(&mut *connection)
    .await?;
    let payload = ChannelRouterMigratedPayload {
        v: 1,
        from_mode: "legacy".into(),
        to_mode: "router".into(),
        migration_version: 66,
        project_id,
        last_user_rowid: last_user.as_ref().map_or(0, |(_, rowid)| *rowid),
        history_policy: "preserve_without_replay".into(),
    };
    session_event::append_on(
        connection,
        conversation_id,
        kind::CHANNEL_ROUTER_MIGRATED,
        "system:router_upgrade",
        None,
        last_user.as_ref().map(|(id, _)| id.as_str()),
        &serde_json::to_string(&payload)?,
    )
    .await?;
    sqlx::query("UPDATE conversations SET router_mode = 1 WHERE id = ?")
        .bind(conversation_id)
        .execute(connection)
        .await?;
    Ok(true)
}
