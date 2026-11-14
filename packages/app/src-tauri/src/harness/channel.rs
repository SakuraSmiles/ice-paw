//! Project channels use Router for every unmentioned user request. Explicit
//! user mentions run the selected members serially in the shared channel stream.
//! Member replies are content only: they never elect a coordinator or enqueue
//! another member. Historical election/mention events remain readable elsewhere.
//!
//! User input is persisted before routing. Inputs arriving during execution stay
//! in the durable backlog; the next idle batch consumes them under a channel
//! claim and ChatState's single-writer guard. Only actual dispatch emits events.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use sqlx::SqlitePool;
use tauri::{AppHandle, Manager};

use crate::commands::agent_cmd::AgentCmd;
use crate::db::models::{ConversationRow, NewMessage};
use crate::db::repo;
use crate::error::{AppError, AppResult};
use crate::harness::chat_state::ChatState;
use crate::harness::event_log::{self, ChannelMentionPayload, EventCtx};
use crate::harness::provider;
use crate::harness::session_runner::{self, AgentTurnInput, TurnEnv};
use crate::infra::protocol::{AttachedFile, ContentBlock};

mod requests;
mod router;

pub(crate) async fn submit_private_delegation(
    ctx: &crate::harness::mcp::client::ToolContext,
    task: &str,
) -> AppResult<String> {
    requests::submit(ctx, task).await
}

/// A user's explicit mention batch remains bounded and preserves mention order.
const MAX_MENTIONS_PER_MSG: usize = 5;
const CHAIN_HEAD_QUIET: Duration = Duration::from_secs(3);
const QUIET_POLL: Duration = Duration::from_secs(2);
const QUIET_TIMEOUT: Duration = Duration::from_secs(30);

/// 用户消息的路由决策（C3 路由表的函数化）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ChannelRoute {
    /// Run only these explicitly mentioned members, in order.
    Members(Vec<String>),
    /// Every request without a valid user mention goes through Router.
    Router,
}

/// 路由附注（诚实披露：截断与非成员过滤都让用户/前端可见，不静默吞）。
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct RouteNotes {
    /// 被 MAX_MENTIONS_PER_MSG 截断掉的数量
    pub truncated: usize,
    /// 被成员资格过滤掉的 mention 数
    pub non_member: usize,
}

/// 路由一条（可能已合并多条积压的）用户消息。
///
/// Explicit mentions are checked for membership, deduplicated and bounded.
/// An empty or invalid mention list always selects Router, regardless of legacy
/// coordinator roles or the stored compatibility-mode field.
pub(crate) fn route_user_message(
    mentions: &[String],
    member_ids: &[String],
) -> (ChannelRoute, RouteNotes) {
    let mut notes = RouteNotes::default();
    let mut valid: Vec<String> = Vec::new();
    for m in mentions {
        if !member_ids.contains(m) {
            notes.non_member += 1;
            continue;
        }
        if !valid.contains(m) {
            valid.push(m.clone());
        }
    }
    if valid.len() > MAX_MENTIONS_PER_MSG {
        notes.truncated = valid.len() - MAX_MENTIONS_PER_MSG;
        valid.truncate(MAX_MENTIONS_PER_MSG);
    }
    if !valid.is_empty() {
        return (ChannelRoute::Members(valid), notes);
    }
    (ChannelRoute::Router, notes)
}

/// Parse explicit user mentions from persisted user input. Member replies never
/// enter this parser for scheduling.
///
/// - `@` 后按**最长前缀**精确匹配成员名（有「张三」「张三丰」时 @张三丰 命中后者）；
/// - 重名歧义（同长度多个不同成员命中）不触发——诚实不猜；
/// - 非成员名忽略（提及非成员不是指令）；
/// - email 场景防御：`@` 前是字母/数字/下划线（xx@yy.com）不算 mention；
/// - 结果去重保序，超过 [`MAX_MENTIONS_PER_MSG`] 截断；
/// - `exclude` optionally narrows a caller-provided candidate set.
pub(crate) fn parse_agent_mentions(
    text: &str,
    members: &[(String, String)],
    exclude: Option<&str>,
) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    for i in 0..chars.len() {
        if chars[i] != '@' {
            continue;
        }
        // email 防御：@ 紧跟在词字符之后不算 mention
        if i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_') {
            continue;
        }
        let rest: String = chars[i + 1..].iter().collect();
        // 最长前缀匹配；同长多命中（重名）= 歧义，跳过该位置
        let mut best: Option<(&String, usize)> = None;
        let mut ambiguous = false;
        for (id, name) in members {
            if name.is_empty() || !rest.starts_with(name.as_str()) {
                continue;
            }
            match best {
                Some((_, len)) if name.chars().count() > len => {
                    best = Some((id, name.chars().count()));
                    ambiguous = false;
                }
                Some((_, len)) if name.chars().count() == len => {
                    // 同名不同 id 才算歧义（同 id 重复入列不会发生）
                    if best.map(|(b, _)| b.as_str()) != Some(id.as_str()) {
                        ambiguous = true;
                    }
                }
                _ => best = Some((id, name.chars().count())),
            }
        }
        let Some((id, _name_len)) = best else {
            continue;
        };
        if ambiguous {
            tracing::info!(target: "ice_paw.channel", "成员名重名歧义，@ 不触发成员回合");
            continue;
        }
        let id = id.clone();
        if Some(id.as_str()) == exclude {
            continue;
        }
        if !out.contains(&id) {
            out.push(id);
        }
    }
    if out.len() > MAX_MENTIONS_PER_MSG {
        out.truncate(MAX_MENTIONS_PER_MSG);
    }
    out
}

/// Explain an explicit user mention without creating another dispatch path.
/// The user's original input is already in persisted history; this context-only
/// brief never becomes a user message or an audit fact.
pub(crate) fn compose_channel_brief(count: usize, roster: &str) -> Vec<ContentBlock> {
    let backlog_note = if count > 1 {
        format!("用户发送了 {count} 条新消息（见上方最近的用户消息），按时间先后理解为递进指示，一并处理。")
    } else {
        "用户在频道发送了新消息（见上方最近的用户消息）。".to_string()
    };
    vec![ContentBlock::text(format!(
        "[频道事实] {backlog_note}用户 @了你，点名由你处理。\n频道成员：{roster}。协作任务由 Router 分派；回复中的 @ 仅是文本，不会自动唤醒其他成员。"
    ))]
}

#[derive(Debug, Clone)]
struct Hop {
    agent_id: String,
}

#[derive(Debug, Default)]
struct ChannelRuntime {
    /// Last user message included in the accepted batch.
    head_msg_id: Option<String>,
    /// Busy or failed preflight must leave the head available for retry.
    head_dispatched: bool,
    turns_taken: usize,
    /// Only explicit user mentions may populate this queue.
    pending: VecDeque<Hop>,
    current: Option<Hop>,
    /// Keep each message's mentions separate from other private-request owners.
    router_mentions: HashMap<String, Vec<String>>,
}

static RUNTIMES: OnceLock<Mutex<HashMap<String, ChannelRuntime>>> = OnceLock::new();

fn runtimes() -> &'static Mutex<HashMap<String, ChannelRuntime>> {
    RUNTIMES.get_or_init(|| Mutex::new(HashMap::new()))
}

// =========================================================================
// 发送入口（chat_cmd 频道分支；C8 两步拆分的第 1 步 + 触发尝试）
// =========================================================================

/// 频道用户消息入口：物化（无条件成功）→ 尝试触发。
///
/// 预处理（附件 materialize / @ 引用展开）与 1v1 同款复用。会话在途就只落流
/// （回合结束触发点读 DB 积压接管）。
///
/// 行 + content_blocks + 附件（分页/字节）+ user_message + attachment 事件——
/// 与 `run_agent_turn` 的 `!pre_materialized` 段镜像（消费回合 pre_materialized=true
/// 跳过同段，两处形态必须保持一致）。纯「落流」无触发语义：调用方决定后续是
/// 打断（Steer 1v1）还是登记积压（频道 C8）。
pub(crate) async fn materialize_user_message(
    pool: &SqlitePool,
    conv: &ConversationRow,
    user_msg_id: &str,
    blocks: Vec<ContentBlock>,
    content_text: &str,
    files: Option<Vec<AttachedFile>>,
) -> AppResult<()> {
    // --- 附件物化（1v1 同款：纯函数不写 DB，spawn_blocking 离开 async worker）---
    let (persist_blocks, attach_db_inputs, attach_file_inputs) = match files {
        Some(files) if !files.is_empty() => {
            crate::infra::file_validation::validate_files(&files)?;
            let mid = user_msg_id.to_string();
            tokio::task::spawn_blocking(move || {
                crate::harness::attachments::materialize_file_blocks(&mid, blocks, &files)
            })
            .await
            .map_err(|e| AppError::Internal(format!("附件处理任务失败: {e}")))??
        }
        _ => (blocks, Vec::new(), Vec::new()),
    };
    // @ 引用展开（快照注入）：与 1v1 同款，失效降级不阻塞
    let persist_blocks = crate::harness::references::materialize_reference_blocks(
        pool,
        &conv.id,
        persist_blocks,
        content_text,
    )
    .await;

    // --- 物化（无条件成功：行 + blocks + 附件 + user_message 事件）---
    let blocks_json = serde_json::to_string(&persist_blocks).unwrap_or_else(|_| "[]".into());
    repo::message::create(
        pool,
        user_msg_id,
        &NewMessage {
            conversation_id: conv.id.clone(),
            role: "user".into(),
            content: content_text.to_string(),
            token_count: None,
            error: None,
            model: None,
        },
    )
    .await?;
    repo::message::update_content_blocks(pool, user_msg_id, &blocks_json).await?;
    if !attach_db_inputs.is_empty() {
        repo::message_attachment::delete_by_message(pool, user_msg_id).await?;
        repo::message_attachment::insert_batch(pool, user_msg_id, &attach_db_inputs).await?;
    }
    if !attach_file_inputs.is_empty() {
        repo::message_attachment_file::delete_by_message(pool, user_msg_id).await?;
        repo::message_attachment_file::insert_batch(pool, user_msg_id, &attach_file_inputs).await?;
    }
    let ev = EventCtx::new(&conv.id, user_msg_id, &conv.agent_id);
    event_log::log_user_message(pool, &ev, user_msg_id, content_text, &persist_blocks, None).await;
    if !attach_db_inputs.is_empty() {
        event_log::log_attachment_stored(
            pool,
            &ev,
            user_msg_id,
            &event_log::AttachmentStoredPayload::Pages {
                v: 1,
                items: attach_db_inputs
                    .iter()
                    .map(|c| event_log::AttachmentPageItem {
                        idx: c.idx,
                        name: c.name.clone(),
                        kind: c.kind.clone(),
                        label: c.label.clone(),
                        token_est: c.token_est,
                    })
                    .collect(),
            },
        )
        .await;
    }
    if !attach_file_inputs.is_empty() {
        event_log::log_attachment_stored(
            pool,
            &ev,
            user_msg_id,
            &event_log::AttachmentStoredPayload::Bytes {
                v: 1,
                items: attach_file_inputs
                    .iter()
                    .map(|f| event_log::AttachmentBytesItem {
                        idx: f.idx,
                        name: f.name.clone(),
                        ext: f.ext.clone(),
                        bytes_len: f.bytes.len(),
                    })
                    .collect(),
            },
        )
        .await;
    }
    Ok(())
}

/// 频道用户消息入口：物化（无条件成功）→ 尝试触发。
///
/// 物化块见 [`materialize_user_message`]（Steer 1v1 与频道共用）；会话在途就只
/// 落流（回合结束触发点读 DB 积压接管）。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_user_send(
    app: &AppHandle,
    pool: &SqlitePool,
    chat_state: &ChatState,
    conv: ConversationRow,
    user_msg_id: String,
    blocks: Vec<ContentBlock>,
    content_text: String,
    files: Option<Vec<AttachedFile>>,
    mentions: Option<Vec<String>>,
) -> AppResult<String> {
    if conv.archived_at.is_some() {
        return Err(AppError::Validation(format!(
            "频道「{}」已归档（原项目已删除）——记录保留为只读，无法继续发送。\
             如需继续协作，请在新项目开启新频道",
            conv.title
        )));
    }
    if conv.project_id.is_none() {
        // C1 边界：散落频道不存在（ensure 只建挂项目的），防御性拒绝
        return Err(AppError::Validation(
            "频道未挂载项目（数据异常）——请重建频道或反馈问题".into(),
        ));
    }

    // A legacy row imported after boot must establish its no-replay boundary
    // before the new user message is saved, never after accepting that input.
    if conv.router_mode == 0 {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        crate::db::channel_router_migration::upgrade_channel_on(&mut tx, &conv.id).await?;
        tx.commit().await?;
    }
    materialize_user_message(pool, &conv, &user_msg_id, blocks, &content_text, files).await?;

    // --- 登记 mentions（内存捷径，consume 时并集）---
    if let Some(list) = mentions.as_deref().filter(|v| !v.is_empty()) {
        let mut map = runtimes().lock().unwrap();
        let rt = map.entry(conv.id.clone()).or_default();
        rt.router_mentions
            .insert(user_msg_id.clone(), list.to_vec());
    }

    // --- 触发尝试（第 2 步）：在途只登记（DB 积压是真相源）---
    if chat_state.is_streaming(&conv.id) {
        tracing::info!(
            target: "ice_paw.channel",
            conv = %conv.id,
            "频道在途回合期间收到用户消息，已落流（回合结束后合并处理）"
        );
        return Ok(user_msg_id);
    }
    let app = app.clone();
    let pool = pool.clone();
    let conv_for_spawn = conv.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(e) = consume_backlog(&app, &pool, &conv_for_spawn).await {
            tracing::warn!(target: "ice_paw.channel", "频道积压消费发起失败: {e}");
        }
    });
    Ok(user_msg_id)
}

// =========================================================================
// 积压消费（新链头路由 + 第一跳）
// =========================================================================

/// Consume a durable user batch. Legacy mode bits and coordinator roles never
/// participate in routing; Router errors cannot fall through to an election.
async fn consume_backlog(
    app: &AppHandle,
    pool: &SqlitePool,
    conv: &ConversationRow,
) -> AppResult<()> {
    let Some(_claim) = router::ConsumeClaim::acquire(&conv.id) else {
        return Ok(());
    };
    if app.state::<ChatState>().is_streaming(&conv.id) {
        return Ok(());
    }
    let members =
        repo::project::list_member_profiles(pool, conv.project_id.as_deref().unwrap_or("")).await?;
    let old_state = {
        let map = runtimes().lock().unwrap();
        map.get(&conv.id).and_then(|rt| {
            rt.head_msg_id
                .clone()
                .map(|head| (head, rt.head_dispatched))
        })
    };
    let backlog = match old_state {
        Some((head, true)) => repo::message::list_user_anchors_after(pool, &conv.id, &head).await?,
        Some((head, false)) => repo::message::list_user_anchors_from(pool, &conv.id, &head).await?,
        None => router::pending_anchors(pool, &conv.id).await?,
    };
    if backlog.is_empty() {
        return Ok(());
    }
    let backlog = router::isolate_request_batch(pool, backlog).await?;
    let mut mentions = router::batch_mentions(pool, &backlog, &members).await?;
    let new_head = backlog.last().expect("nonempty backlog").message_id.clone();
    let (cancelled, previous_head) = {
        let mut map = runtimes().lock().unwrap();
        let rt = map.entry(conv.id.clone()).or_default();
        let cancelled = std::mem::take(&mut rt.pending);
        let previous_head = rt.head_msg_id.clone().unwrap_or_else(|| new_head.clone());
        rt.turns_taken = 0;
        for anchor in &backlog {
            if let Some(ids) = rt.router_mentions.remove(&anchor.message_id) {
                for id in ids {
                    if !mentions.contains(&id) {
                        mentions.push(id);
                    }
                }
            }
        }
        (cancelled, previous_head)
    };
    for hop in cancelled {
        emit_mention_blocked(pool, &conv.id, &previous_head, &hop, "user_preempted").await;
    }
    let member_ids: Vec<_> = members
        .iter()
        .map(|member| member.agent_id.clone())
        .collect();
    let (route, notes) = route_user_message(&mentions, &member_ids);
    if notes.truncated > 0 || notes.non_member > 0 {
        tracing::info!(target: "ice_paw.channel", conv = %conv.id,
            truncated = notes.truncated, non_member = notes.non_member,
            "mentions 路由调整（截断/非成员过滤）");
    }
    match route {
        ChannelRoute::Router => {
            let cancel = app.state::<ChatState>().start(&conv.id)?;
            {
                let mut map = runtimes().lock().unwrap();
                let rt = map.entry(conv.id.clone()).or_default();
                rt.head_msg_id = Some(new_head.clone());
                rt.head_dispatched = true;
                rt.current = None;
            }
            router::spawn(
                app.clone(),
                pool.clone(),
                conv.clone(),
                new_head,
                backlog,
                cancel,
            );
            Ok(())
        }
        ChannelRoute::Members(ids) => {
            {
                let mut map = runtimes().lock().unwrap();
                let rt = map.entry(conv.id.clone()).or_default();
                rt.pending = ids.into_iter().map(|agent_id| Hop { agent_id }).collect();
                rt.head_msg_id = Some(new_head);
                rt.head_dispatched = false;
            }
            run_next_hop(app, pool, conv, &members, backlog.len()).await
        }
    }
}

enum NextStep {
    Stop {
        finish: bool,
    },
    Go {
        hop: Hop,
        head: String,
        hop_index: u32,
        chain_remaining: u32,
    },
}

/// Take only members that the user already named. Assistant text is not an
/// input to the queue, so completion cannot create an automatic relay.
fn next_explicit_member(rt: &mut ChannelRuntime) -> NextStep {
    if let Some(hop) = rt.pending.pop_front() {
        let head = rt.head_msg_id.clone().unwrap_or_default();
        rt.turns_taken += 1;
        let hop_index = rt.turns_taken as u32;
        let chain_remaining = rt.pending.len() as u32;
        rt.current = Some(hop.clone());
        NextStep::Go {
            hop,
            head,
            hop_index,
            chain_remaining,
        }
    } else {
        NextStep::Stop {
            finish: rt.current.is_none(),
        }
    }
}

/// Run explicit members serially. Failed member preflight keeps the existing
/// isolation behavior: notify the affected Agent and continue other user targets.
async fn run_next_hop(
    app: &AppHandle,
    pool: &SqlitePool,
    conv: &ConversationRow,
    members: &[repo::project::ProjectMemberProfile],
    backlog_count: usize,
) -> AppResult<()> {
    loop {
        let step = {
            let mut map = runtimes().lock().unwrap();
            let Some(rt) = map.get_mut(&conv.id) else {
                return Ok(());
            };
            next_explicit_member(rt)
        };
        let (hop, head, hop_index, chain_remaining) = match step {
            NextStep::Stop { finish } => {
                if finish {
                    finish_chain(&conv.id);
                }
                return Ok(());
            }
            NextStep::Go {
                hop,
                head,
                hop_index,
                chain_remaining,
            } => (hop, head, hop_index, chain_remaining),
        };

        // --- 凭据预检（失败跳过该跳，链继续；跳没跑成不发正常事件）---
        let agent_cmd = app.state::<Arc<dyn AgentCmd>>().inner().clone();
        let creds = match agent_cmd.get_with_credentials(&hop.agent_id).await {
            Ok(c) => c,
            Err(e) => {
                super::config_failure::notify_config_blocked(
                    app,
                    &conv.id,
                    &hop.agent_id,
                    &e,
                    "频道消息已保留；本次跳过该 Agent，其他成员不受该配置错误影响。",
                );
                tracing::warn!(
                    target: "ice_paw.channel",
                    conv = %conv.id,
                    member = %hop.agent_id,
                    "成员凭据/档案读取失败（跳过该跳）: {e}"
                );
                clear_current(&conv.id, &hop.agent_id);
                continue;
            }
        };
        let llm_provider = match provider::create_provider(
            &creds.agent.provider,
            &creds.agent.model,
            creds.base_url.as_deref(),
            creds.agent.cache_prompt != 0,
        ) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    target: "ice_paw.channel",
                    conv = %conv.id,
                    member = %hop.agent_id,
                    "成员 provider 创建失败（跳过该跳）: {e}"
                );
                clear_current(&conv.id, &hop.agent_id);
                continue;
            }
        };

        // --- 单写者仲裁（忙 = 消息留流，触发点接手）---
        let chat_state = app.state::<ChatState>().inner().clone();
        let Ok(cancel_token) = chat_state.start(&conv.id) else {
            // 放回队首；本轮结束的 turn_ended watcher 会再走 consume/run。
            // No execution started: keep the explicit target available.
            let mut map = runtimes().lock().unwrap();
            if let Some(rt) = map.get_mut(&conv.id) {
                rt.pending.push_front(hop.clone());
                rt.current = None;
                rt.turns_taken = rt.turns_taken.saturating_sub(1);
            }
            tracing::info!(
                target: "ice_paw.channel",
                conv = %conv.id,
                "频道会话忙，跳暂缓（回合结束后接手）"
            );
            return Ok(());
        };

        // RAII 兜底：start 成功后、spawn 前的任何 `?` 早退自动 unregister
        //（chat_cmd 同款；spawn 成功后注销责任移交 stream_loop 的 finalize_*）
        let conv_id_guard = conv.id.clone();
        let cancel_guard = scopeguard::guard((), |_| chat_state.unregister(&conv_id_guard));

        // --- 跳确定发生：mention 事实事件（此时才发——凭据失败/忙回退不发）---
        emit_mention(pool, &conv.id, &head, &hop, hop_index, chain_remaining).await;

        // --- 回合起跑（pre_materialized：用户侧已物化，llm_blocks 只装事实简报）---
        let roster = members
            .iter()
            .map(|member| member.name.as_str())
            .collect::<Vec<_>>()
            .join("、");
        let brief = compose_channel_brief(backlog_count.max(1), &roster);
        let brief_text = ContentBlock::join_text(&brief);
        // 4.4：简报文本是引擎语境说明非用户意图——检索 query 用链头用户消息
        // 原话（head 行 content）；行缺失/读失败回落简报（None → runner 兜底）。
        let relevance_query = match repo::message::find_by_id(pool, &head).await {
            Ok(Some(row)) => Some(row.content),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(target: "ice_paw.channel", "链头用户消息原话读取失败（query 回落简报）: {e}");
                None
            }
        };
        let fallback =
            crate::harness::fallback_plan::production_fallback_plan(app, pool, &creds.agent);

        // fire-and-forget：完成信号 drop（chat_cmd 用户路径同款），后续跳由
        // turn_ended watcher 驱动——本函数不等待回合完成。
        let _done = session_runner::run_agent_turn(
            &TurnEnv {
                emitter: crate::harness::r#loop::emitter::tauri_emitter(
                    app.clone(),
                    conv.id.clone(),
                ),
                tool_app: Some(app.clone()),
                pool: pool.clone(),
                route_registry: app
                    .state::<crate::harness::read_route::ReadRouteRegistry>()
                    .inner(),
                chat_state: chat_state.clone(),
                global_registry: Arc::clone(
                    app.state::<Arc<crate::harness::mcp::McpRegistry>>().inner(),
                ),
                mcp_manager: Arc::clone(
                    app.state::<Arc<crate::harness::mcp::McpServerManager>>()
                        .inner(),
                ),
                auth_registry: app
                    .state::<crate::harness::tool_executor::ToolAuthRegistry>()
                    .inner()
                    .clone(),
                auth_sessions: app
                    .state::<crate::harness::authority::AuthSessionRegistry>()
                    .inner()
                    .clone(),
            },
            AgentTurnInput {
                conv: conv.clone(),
                agent: creds.agent.clone(),
                hooks: creds.hooks,
                word_style_profile: creds.word_style_profile,
                provider: llm_provider,
                api_key: creds.api_key,
                // 链头锚定（reconcile 对齐）：链内所有跳的 turn_id 恒 = head
                user_msg_id: head.clone(),
                content_text: brief_text,
                relevance_query,
                llm_blocks: brief,
                persist_blocks: Vec::new(), // pre_materialized：不落用户侧
                attach_db_inputs: Vec::new(),
                attach_file_inputs: Vec::new(),
                emit_user_blocks: false,
                incoming_source: None,
                sender_name: Some(creds.agent.name.clone()),
                pre_materialized: true,
                tools_enabled: true,
                model_override: None,
                cancel_token,
                // 成员自己的链（委派子会话同权：自链优先）
                fallback,
            },
        )
        .await?;
        // spawn 成功：注销责任已移交 stream_loop，解除守卫
        scopeguard::ScopeGuard::into_inner(cancel_guard);
        // 链头此刻起才算「已派发」——重消费边界从含头切回严格之后。
        //（busy 回退/凭据失败 continue 等未发起路径不置位：跳没跑成 = 未派发。）
        {
            let mut map = runtimes().lock().unwrap();
            if let Some(rt) = map.get_mut(&conv.id) {
                rt.head_dispatched = true;
            }
        }
        tracing::info!(
            target: "ice_paw.channel",
            conv = %conv.id,
            member = %hop.agent_id,
            "频道成员回合已发起"
        );
        return Ok(());
    }
}

// =========================================================================
// 回合结束触发点（EVENT_BUS 订阅 turn_ended；inbox drain watcher 同款模式）
// =========================================================================

/// Only actual Router batches and member turns wake the channel. Historical
/// coordinator/election events never trigger execution.
pub fn spawn_channel_watcher(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut rx = event_log::event_bus().subscribe();
        loop {
            match rx.recv().await {
                Ok(note) if note.kind == router::BATCH_SETTLED => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        on_router_settled(&app, &note.conversation_id).await;
                    });
                }
                Ok(note) if note.kind == event_log::kind::TURN_ENDED => {
                    let app = app.clone();
                    tauri::async_runtime::spawn(async move {
                        on_channel_turn_ended(&app, &note.conversation_id).await;
                    });
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(target: "ice_paw.channel",
                        "频道观察者丢帧（{n}），本次触发跳过——下次触发源会再触发");
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

async fn on_router_settled(app: &AppHandle, conv_id: &str) {
    let pool = app.state::<SqlitePool>().inner().clone();
    let Ok(conv) = repo::conversation::get_by_id(&pool, conv_id).await else {
        return;
    };
    if conv.kind != "channel"
        || conv.archived_at.is_some()
        || app.state::<ChatState>().is_streaming(conv_id)
    {
        return;
    }
    // One short quiet window merges inputs typed while tasks were executing.
    tokio::time::sleep(CHAIN_HEAD_QUIET).await;
    if let Err(error) = consume_backlog(app, &pool, &conv).await {
        tracing::warn!(target: "ice_paw.router", conversation_id = conv_id,
            "Router 后续消息消费失败: {error}");
    }
}

/// 频道回合结束处理（核心触发点）。
async fn on_channel_turn_ended(app: &AppHandle, conv_id: &str) {
    let pool = app.state::<SqlitePool>().inner().clone();
    let conv = match repo::conversation::get_by_id(&pool, conv_id).await {
        Ok(c) => c,
        Err(_) => return, // 会话已删（CASCADE 清事件），无事可做
    };
    if conv.kind != "channel" || conv.archived_at.is_some() {
        return;
    }

    // 等静默（turn_ended 广播先于 cleanup unregister）
    let chat_state = app.state::<ChatState>().inner().clone();
    let deadline = Instant::now() + QUIET_TIMEOUT;
    while chat_state.is_streaming(conv_id) {
        if Instant::now() >= deadline {
            tracing::info!(
                target: "ice_paw.channel",
                conv = conv_id,
                "触发点等待静默超时（{QUIET_TIMEOUT:?}），本轮放弃——下次触发源接手"
            );
            return;
        }
        tokio::time::sleep(QUIET_POLL).await;
    }

    // --- sender sweep（C10 行侧：链头起、IS NULL 的 assistant 行打执行成员）---
    let (head, current) = {
        let mut map = runtimes().lock().unwrap();
        match map.get_mut(conv_id) {
            Some(rt) => {
                let head = rt.head_msg_id.clone();
                let cur = rt.current.take();
                (head, cur)
            }
            None => return, // 无链状态（非频道引擎发起的回合）
        }
    };
    let Some(head) = head else { return };
    if let Some(hop) = &current {
        match repo::message::sweep_sender_for_channel_turn(&pool, conv_id, &head, &hop.agent_id)
            .await
        {
            Ok(n) if n > 0 => {
                tracing::debug!(
                    target: "ice_paw.channel",
                    conv = conv_id,
                    member = %hop.agent_id,
                    "sender sweep: {n} 条 assistant 行归属已标注"
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(target: "ice_paw.channel", "sender sweep 失败: {e}"),
        }
    }
    // --- 抢占检查：链头之后有新 user 行 = 用户在回合期间插话 ---
    let backlog = match repo::message::list_user_anchors_after(&pool, conv_id, &head).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(target: "ice_paw.channel", "积压查询失败: {e}");
            return;
        }
    };
    if !backlog.is_empty() {
        // 静默窗口：说完一起听（窗口内又有新 user 行 → 重置继续等）
        let mut seen = backlog.len();
        let deadline = Instant::now() + QUIET_TIMEOUT;
        loop {
            tokio::time::sleep(CHAIN_HEAD_QUIET).await;
            match repo::message::list_user_anchors_after(&pool, conv_id, &head).await {
                Ok(b) if b.len() > seen => seen = b.len(),
                Ok(_) => break,
                Err(_) => break,
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        if let Err(e) = consume_backlog(app, &pool, &conv).await {
            tracing::warn!(target: "ice_paw.channel", "抢占后积压消费失败: {e}");
        }
        return;
    }

    // No new user input: only continue the user's remaining explicit targets.
    // Do not inspect assistant text for @ names or coordinator election signals.
    let has_pending = {
        let map = runtimes().lock().unwrap();
        map.get(conv_id).is_some_and(|rt| !rt.pending.is_empty())
    };
    if has_pending {
        let members = match repo::project::list_member_profiles(
            &pool,
            conv.project_id.as_deref().unwrap_or(""),
        )
        .await
        {
            Ok(members) => members,
            Err(error) => {
                tracing::warn!(target: "ice_paw.channel", "频道成员读取失败: {error}");
                return;
            }
        };
        if let Err(error) = run_next_hop(app, &pool, &conv, &members, 1).await {
            tracing::warn!(target: "ice_paw.channel", "用户点名成员回合发起失败: {error}");
        }
    } else {
        finish_chain(conv_id);
    }
}

// =========================================================================
// 事件发射与 runtime 小工具
// =========================================================================

/// A user-requested member turn; historical relay payloads remain readable.
///
/// turn_id/message_id 都锚链头——`chain:{链头id}` 三侧同归组键（事件词表
/// 注释 / 引擎 / 前端轨迹），事件归组到链头回合；对账侧 channel_mention 属
/// derive skip 臂，不参与行派生。
async fn emit_mention(
    pool: &SqlitePool,
    conv_id: &str,
    head: &str,
    hop: &Hop,
    hop_index: u32,
    chain_remaining: u32,
) {
    let ctx = EventCtx::new(conv_id, &format!("chain:{head}"), &hop.agent_id);
    event_log::log_channel_mention(
        pool,
        &ctx,
        head,
        &ChannelMentionPayload {
            v: 1,
            from_agent_id: None,
            to_agent_id: hop.agent_id.clone(),
            broadcast: false,
            hop_index,
            chain_remaining,
            blocked_reason: None,
        },
    )
    .await;
}

/// 护栏拦截的 mention 事实（blocked_reason 必填；hop 计数无意义置 0）。
async fn emit_mention_blocked(
    pool: &SqlitePool,
    conv_id: &str,
    head: &str,
    hop: &Hop,
    reason: &str,
) {
    let ctx = EventCtx::new(conv_id, &format!("chain:{head}"), &hop.agent_id);
    event_log::log_channel_mention(
        pool,
        &ctx,
        head,
        &ChannelMentionPayload {
            v: 1,
            from_agent_id: None,
            to_agent_id: hop.agent_id.clone(),
            broadcast: false,
            hop_index: 0,
            chain_remaining: 0,
            blocked_reason: Some(reason.to_string()),
        },
    )
    .await;
}

/// 链终结：清理 runtime（head 一并丢弃——下次用户消息新建链）。
fn finish_chain(conv_id: &str) {
    runtimes().lock().unwrap().remove(conv_id);
}

/// 清除在途跳标记（凭据失败等未发起场景）。
fn clear_current(conv_id: &str, agent_id: &str) {
    let mut map = runtimes().lock().unwrap();
    if let Some(rt) = map.get_mut(conv_id) {
        if rt.current.as_ref().map(|h| h.agent_id.as_str()) == Some(agent_id) {
            rt.current = None;
        }
    }
}

#[cfg(test)]
mod tests;
