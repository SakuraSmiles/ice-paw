//! Session Runner — 单次 agent 回合的可复用编排内核（多 agent 协作 MA-1）
//!
//! 从 `commands/chat_cmd.rs::send_message` 的编排主体抽出的「一次完整 agent 回合」：
//! 历史解析（read_route）→ Pipeline 拼装 → 落库（用户消息 + 事件 + assistant 占位）
//! → 预算/工具组装 → ConversationStart 钩子 → spawn 流式循环。
//!
//! 两个调用方：
//! - **用户发送**（`send_message` 命令）：fire-and-forget——拿到完成信号 Receiver
//!   后直接 drop，前端靠流式事件感知进度；
//! - **agent 委派**（`mcp::delegate`）：inline await 完成信号，取回 [`TurnSummary`]
//!   作为 tool_result 回传主 agent。
//!
//! ## 完成信号（TurnSummary）
//!
//! 不改 loop_engine 的任何返回路径：`stream_loop` 返回后从**事件日志**读取本 turn
//! 的 `turn_ended` 事件（termination/rounds/usage）+ 最终 assistant 正文（messages
//! 表）。这是「真相在产物」原则的直接应用——MA-2 任务台账读取同一事实源。
//! 保序保证：`turn_ended` 先于 cleanup()/unregister inline 落库是 event_log 的
//! 硬规则，`stream_loop` 返回时事件必已在库。
//!
//! ## 取消
//!
//! cancel_token 由**调用方**创建并注册 ChatState（两条路径语义不同：用户路径
//! `chat_state.start()` 新建并拒绝重入；委派路径 `parent.child_token()` 级联取消），
//! runner 只消费。spawn 后的注销责任在流式任务的 RAII 守卫（见 [`spawn_stream_loop`]）。

use std::collections::HashSet;
use std::sync::Arc;

use sqlx::SqlitePool;
use tauri::AppHandle;
use uuid::Uuid;

use crate::db::models::{ConversationRow, HookConfig, HookPoint, NewMessage};
use crate::db::repo;
use crate::error::AppResult;
use crate::harness::budget::LoopBudget;
use crate::harness::chat_state::CancellationToken;
use crate::harness::event_log::{self, EventCtx};
use crate::harness::hooks::{has_actions, run_hooks};
use crate::harness::mcp::{McpClient, McpRegistry, McpServerManager};
use crate::harness::read_route::ReadRouteRegistry;
use crate::harness::tool_executor::{build_tool_ctx, ToolAuthRegistry};
use crate::infra::protocol::{ContentBlock, LlmProvider, TokenUsage};

use crate::context::pipeline::{AssembledContext, PipelineContext, PipelineRunner};

/// 一次完整 agent 回合的终态摘要（完成信号负载）。
///
/// 数据源：`turn_ended` 事件 + 最终 assistant 消息正文（见模块注释）。
/// 消费方是 delegate v2 的 tool_result 回传（`mcp::delegate`）。
#[derive(Debug, Clone)]
pub(crate) struct TurnSummary {
    /// 终止原因（复用 finish_reason 词表：stop / tool_use / budget_exceeded / abort / ...）
    pub finish_reason: String,
    /// 异常终态的错误事实（已脱敏）；纯用户取消与正常完成为 None。
    /// 无法读取终态/错误证据时携带不确定原因，不能据 abort 字样推断用户停止。
    pub error: Option<String>,
    /// 最终 assistant 正文（回传给委派方的结果；异常路径为空串）
    pub final_text: String,
    /// 本 turn 完成的 LLM 轮数
    pub rounds: u32,
    /// 多轮 usage 合成（provider 未返回时 None）
    pub usage: Option<TokenUsage>,
}

/// 环境依赖（Tauri managed state 快照，调用方从 State 取出传入）。
pub(crate) struct TurnEnv<'a> {
    /// 对外进度事件出口（S6：编排与循环统一走 LoopEmitter，循环链零 AppHandle）。
    pub emitter: Arc<dyn crate::harness::r#loop::emitter::LoopEmitter>,
    /// 工具上下文注入用真句柄（ToolContext.app_handle；proposal/delegate 工具需要）。
    pub tool_app: Option<AppHandle>,
    pub pool: SqlitePool,
    /// 读路径路由缓存（全局共享实例的引用）
    pub route_registry: &'a ReadRouteRegistry,
    /// 在途会话注册表（P1：resolve_for_turn 的后台刷新等会话静默用；
    /// Clone = Arc 共享，与 chat_cmd 持有的是同一实例）
    pub chat_state: crate::harness::chat_state::ChatState,
    /// 全局 MCP 注册表（工具组装快照来源）
    pub global_registry: Arc<McpRegistry>,
    pub mcp_manager: Arc<McpServerManager>,
    /// 工具授权注册表（与 lib.rs install_listener 同一实例）
    pub auth_registry: ToolAuthRegistry,
    /// 会话级授权记忆注册表（L0：conv_id → PathAuthSession 跨轮持久；
    /// 同一 conversation 的多次回合共享授权表，委派预授权 seed 也走此处）
    pub auth_sessions: crate::harness::authority::AuthSessionRegistry,
}

/// 一回合的输入（调用方完成输入预处理后打包传入）。
///
/// 预处理（附件 materialize / 视觉元提示 / cancel token 注册）留在调用方：
/// 用户路径的预处理面向前端输入（files/图片校验），委派路径是纯文本任务——
/// 两条路径在「历史解析 → Pipeline → 落库 → 循环」处汇合，正是本内核的边界。
pub(crate) struct AgentTurnInput {
    pub conv: ConversationRow,
    /// 目标 agent（委派时 = 专家 agent，与发起方无关——专家用自己的模型）
    pub agent: crate::db::models::AgentRow,
    /// agent.yaml 钩子配置
    pub hooks: HookConfig,
    /// Word 文档样式偏好（agent.yaml `word_style_profile`；hooks 同款纯文件
    /// 旁路——非空时注入 system prompt「Word 文档样式偏好」小节，D12 双轨承载之一）
    pub word_style_profile: Option<String>,
    pub provider: Arc<dyn LlmProvider>,
    pub api_key: String,
    /// 预生成的用户消息 ID（附件分页提示里已嵌此 id，必须复用）
    pub user_msg_id: String,
    /// 用户消息正文（落库 content；检索 query 走 relevance_query，None 回落本值）
    pub content_text: String,
    /// 检索相关性 query（Pipeline current_user_query + 工具相关性排序用）。
    /// Steer/频道简报回合的 content_text 是引擎语境说明非用户意图——作 query
    /// 会污染工具相关性排序；此字段传用户原话。None = 用 content_text。
    pub relevance_query: Option<String>,
    /// 发给 LLM 的用户 blocks（materialize + 视觉元提示后）
    pub llm_blocks: Vec<ContentBlock>,
    /// 落库/事件用的原始 blocks（用户真实发送内容，不含视觉适配视图）
    pub persist_blocks: Vec<ContentBlock>,
    /// 大附件分页块（Pipeline 成功后与消息行同批写入）
    pub attach_db_inputs: Vec<repo::message_attachment::AttachmentChunkInput>,
    /// 视觉候选原始字节（扫描件等）
    pub attach_file_inputs: Vec<repo::message_attachment_file::AttachmentFileInput>,
    /// chat:start 是否携带 user_content_blocks（含附件时 patch 前端乐观消息）
    pub emit_user_blocks: bool,
    /// MA-3 来件来源元数据（消费回合专属；普通/委派回合 None）——落
    /// messages.incoming_source（migration 53）+ user_message 事件 payload，
    /// 前端 incoming 卡的权威数据源。
    pub incoming_source: Option<crate::harness::event_log::IncomingSourceMeta>,
    /// 频道 v1：执行成员名字快照——EventCtx.sender_name → assistant 事件
    /// payload.sender（C10 双轨事件侧）+ 行级 sender sweep 的名字来源。
    /// 1v1 / 委派回合 None（隐含会话 agent / 委派归父，无需标注）。
    pub sender_name: Option<String>,
    /// 频道 v1：用户消息已由发送入口物化（C8 两步拆分——行/事件/附件全在流里，
    /// 回合只负责起跑）。true 时跳过用户侧落库与 user_message/attachment 事件
    /// （重复 INSERT 会 PK 冲突，重复事件会污染对账平面）。链头锚定约定：
    /// `user_msg_id` = 本链**最后一条**用户消息 id（reconcile 走查按位置把其后的
    /// assistant 行归到最新 user 锚点下，事件侧 turn_id 必须同锚才构造性对齐）。
    pub pre_materialized: bool,
    pub tools_enabled: bool,
    pub model_override: Option<String>,
    /// 已注册到 ChatState 的取消令牌（用户=新建；委派=父 token 的子链）
    pub cancel_token: CancellationToken,
    /// 降级链（B2-S2）：agent 行 fallback_profile_ids 解析产物 + resolver。
    /// 调用方组装（生产 ProfileFallbackResolver；e2e 注入 MapResolver）；
    /// 空链 = legacy 行为逐字节等价。
    pub fallback: crate::harness::r#loop::fallback::FallbackPlan,
}

/// 运行一次完整 agent 回合（不阻塞等待循环完成）。
///
/// 返回完成信号 Receiver：用户路径直接 drop；委派路径 `rx.await`（配壁钟护栏）
/// 取回 [`TurnSummary`]。spawn 失败前的任何早退返回 `Err`（不落任何 DB 行——
/// 与原 send_message 的「无孤儿用户消息」语义一致）。
pub(crate) async fn run_agent_turn(
    env: &TurnEnv<'_>,
    input: AgentTurnInput,
) -> AppResult<tokio::sync::oneshot::Receiver<TurnSummary>> {
    run_agent_turn_with_tool_grants(env, input, HashSet::new()).await
}

/// Autonomous Router children use the same hard ceiling as temporary workers.
/// The launch audit also preserves this fact if the Router entity is later
/// removed; ordinary private-chat delegation keeps its existing soft policy.
async fn resolve_hard_budget(
    pool: &SqlitePool,
    agent_kind: &str,
    conversation_kind: &str,
    initiator_agent_id: Option<&str>,
    conversation_id: &str,
) -> AppResult<bool> {
    if agent_kind == "ephemeral" || conversation_kind == "worker" {
        return Ok(true);
    }
    if conversation_kind != "delegation" {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id = ? AND agent_kind = 'router') \
         OR EXISTS(SELECT 1 FROM session_events WHERE session_id = ? AND kind = 'router_attachment_access')",
    )
    .bind(initiator_agent_id.unwrap_or_default())
    .bind(conversation_id)
    .fetch_one(pool)
    .await?)
}

/// 带调用方本轮预授权的同一执行路径。预授权仅随本轮句柄传入循环，
/// 不 seed AuthSessionRegistry；失败、取消、结束都不会留下自动授权。
pub(crate) async fn run_agent_turn_with_tool_grants(
    env: &TurnEnv<'_>,
    input: AgentTurnInput,
    turn_tool_grants: HashSet<String>,
) -> AppResult<tokio::sync::oneshot::Receiver<TurnSummary>> {
    // Router model calls have a separate, tool-free decision path. Its system
    // entity and audit stream must never become a normal chat/Inbox/tool turn,
    // even when reached through a trajectory link or another internal caller.
    if input.conv.kind == "router" || input.agent.agent_kind == "router" {
        return Err(crate::error::AppError::Validation(
            "Router 决策记录为只读：系统会话用于保存调度审计，不能发送消息或执行工具。请回到项目频道提交任务。".into(),
        ));
    }
    let AgentTurnInput {
        conv,
        agent,
        hooks,
        word_style_profile,
        provider: llm_provider,
        api_key,
        user_msg_id,
        content_text,
        relevance_query,
        llm_blocks: final_blocks,
        persist_blocks,
        attach_db_inputs,
        attach_file_inputs,
        emit_user_blocks,
        incoming_source,
        sender_name,
        pre_materialized,
        tools_enabled,
        model_override,
        cancel_token,
        fallback,
    } = input;
    // 检索 query：显式传入（Steer/频道简报回合的用户原话）优先，None 回落
    // content_text（普通/inbox/delegate 路径零变化）。
    let relevance = relevance_query.unwrap_or_else(|| content_text.clone());

    let conv_id = conv.id.clone();
    let pool = &env.pool;
    let hard_budget = resolve_hard_budget(
        pool, &agent.agent_kind, &conv.kind, conv.initiator_agent_id.as_deref(), &conv_id,
    ).await?;

    // --- 历史解析（session-events Phase 2B：事件派生是唯一读路径） ---
    // legacy 拼装已退役（S1）：resolve 仅作健康监控——非 Derive 说明该会话存在
    // 对账 diff / 混合纪元 / 零事件残留，error 后**照常派生**（历史可能缺行，
    // 不再静默回退）。排查走 reconcile_session / get_read_route_status；
    // 回滚 = revert 阶段 1 commit（messages 表双写持续，Legacy 可整体恢复）。
    // P1：走热路径变体（指纹过期先返回旧决策 + 后台刷新），发送不同步等全量对账。
    let route = env
        .route_registry
        .resolve_for_turn(pool, &conv_id, &env.chat_state)
        .await?;
    if route.route != crate::harness::read_route::ReadRoute::Derive {
        // no_events_empty = 新建未发消息的空会话（零事件零行）——正常形态，
        // 不值得 error 级告警；其余非绿（有行零事件 / 对账 diff / 混合纪元）
        // 才是「派生历史可能缺行」的 bug 嫌疑，保持 error。
        if route.reason == "no_events_empty" {
            tracing::debug!(
                target: "ice_paw.read_route",
                conv = %conv_id,
                "空会话（零事件零行）：派生空历史，正常形态"
            );
        } else {
            tracing::error!(
                target: "ice_paw.read_route",
                conv = %conv_id,
                reason = %route.reason,
                diffs = route.diffs,
                "会话读路径非绿（已无 legacy 兜底）：派生历史可能缺行，排查 reconcile_session"
            );
        }
    }
    let history = crate::harness::read_route::load_history_from_events(pool, &conv_id).await?;
    // 最近 10 条工具消息名（loop_engine 动态工具打分用）
    let tool_call_history = repo::message::list_recent_tool_names(pool, &conv_id, 10).await?;

    // 上下文窗口（agent 显式 → 模型能力入口 → 128K 兜底）；max_input_tokens 由
    // TokenWindowStage（硬裁）+ MemoryStage（折叠）消费。
    let context_window = agent
        .context_window
        .map(|v| v as usize)
        .or_else(|| {
            crate::harness::capabilities::context_window(
                &agent.provider,
                &agent.model,
                agent.model_profile_id.as_deref(),
            )
        })
        .unwrap_or(128_000);

    // --- Pipeline 拼装（Template → OsContext → SystemPrompt → History →
    //     ToolFailureFold → Memory → TokenWindow → Final） ---
    let mut pipeline_ctx = PipelineContext::new(
        pool.clone(),
        agent.clone(),
        None,
        history,
        final_blocks,
        tools_enabled,
        Some(relevance.clone()),
        tool_call_history.clone(),
        crate::context::token::ContextBudget {
            max_input_tokens: context_window,
        },
        conv_id.clone(),
        cancel_token.clone(),
    );
    // session-events（Phase 0）：turn 归属键，MemoryStage 的 summary_* 事件用
    pipeline_ctx.turn_id = Some(user_msg_id.clone());

    // Word 文档样式偏好（agent.yaml 纯文件旁路）：SystemPromptStage 在非空时
    // 注入「Word 文档样式偏好」小节（delegation_hint 同款字段穿透）。
    pipeline_ctx.word_style_profile = word_style_profile;

    // 频道协作纪律（channel v1）：仅频道会话注入结构差异纪律（多人共享流 /
    // @ 交接 / 不重复劳动），1v1 与 delegation 子会话不注入。
    pipeline_ctx.channel_hint =
        (conv.kind == "channel").then_some(crate::context::system_prompt::CHANNEL_HINT);

    // chat:processing 心跳通道：把 emitter 注入 Pipeline，让 ModalCapabilityStage
    // 在 OCR 每张图完成后 emit 心跳（撑住前端 60s 静默超时窗口，多图串行 OCR 易超）。
    // 与 session-event-log 分工：本字段走的瞬态 UI 事件通道（LoopEmitter），
    // 不落库、不入轨迹。
    pipeline_ctx.emitter = Some(env.emitter.clone());

    // 项目 workspace + 上下文目录注入 Pipeline
    if let Some(ref pid) = conv.project_id {
        if let Ok(proj) = repo::project::get_by_id(pool, pid).await {
            pipeline_ctx.project_workspace = proj.workspace_path;
        }
        // 项目上下文目录：{default_ws}/projects/{project_id}/
        if let Ok(prefs) = repo::preferences::get_all(pool).await {
            if let Some(ref ws) = prefs.default_workspace_path {
                let dir = format!("{}/projects/{}", ws.trim_end_matches(['/', '\\']), pid);
                pipeline_ctx.project_context_dir = Some(dir);
            }
        }
    }

    // 事2：注入已解析的 agent API key，供 ModalCapabilityStage 收集视觉凭据。
    // 空 key 也允许（agent 可能用 base_url 免 key）。
    pipeline_ctx.api_key = Some(api_key.clone());

    // 视觉凭据链注入（ModelProfile Phase 1）：profile 引用链要 AppHandle 解
    // Stronghold key，Pipeline 保持 Tauri-free → 此处一次解析注入（api_key 同款
    // 先例）。tool_app 缺失（测试）→ None → gather 走旧格式回落。
    pipeline_ctx.vision_candidates =
        crate::harness::modal::gather_vision_candidates(env.tool_app.as_ref(), pool).await;

    // MA-1：可调度清单注入——主 agent 感知「能调度谁」（项目成员优先，否则全部
    // agent，见 delegate::resolve_dispatchable）。仅 1v1 用户会话：delegation 子
    // 会话没有 delegate 工具（下方组装期按 kind 注册），频道回合同样不注册
    // （2026-09-11 翻转「频道同权」——清单注入会指引模型调用不存在的工具）。
    // 解析失败降级为跳过注入（不阻塞发送；工具调用时还有集合校验兜底）。
    if tools_enabled && conv.kind == "chat" {
        match crate::harness::mcp::delegate::resolve_dispatchable(
            pool,
            conv.project_id.as_deref(),
            &conv.agent_id,
        )
        .await
        {
            Ok(list) if !list.is_empty() => {
                pipeline_ctx.delegation_hint = Some(
                    crate::harness::mcp::delegate::build_dispatch_hint(
                        &list,
                        conv.project_id.is_some(),
                    ),
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(
                target: "ice_paw.delegate",
                "解析可调度集合失败（跳过清单注入）: {e}"
            ),
        }
    }

    // M1.5: 构造 LlmSummaryProvider 注入 Pipeline
    use crate::context::memory::SummaryProvider;
    use crate::harness::summary_provider::LlmSummaryProvider;
    let summary_provider: Box<dyn SummaryProvider> = Box::new(LlmSummaryProvider::new(
        llm_provider.clone(),
        api_key.clone(),
    ));
    // chat:processing 心跳：Pipeline 入口。给前端"我正在拼装上下文"信号——
    // OCR / Memory / TokenWindow / FinalAssemble 各 Stage 跑完的总时间可能超过
    // 60s（多图 OCR + 大历史摘要折叠）。前端收到即重置静默计时器。
    crate::harness::r#loop::emitter::emit_ser(
        env.emitter.as_ref(),
        "chat:processing",
        &crate::infra::protocol::ChatProcessingPayload {
            conversation_id: conv_id.clone(),
            stage: "pipeline",
            message: "正在处理上下文".into(),
            progress: None,
        },
    );
    PipelineRunner::default_pipeline(pool, Some(summary_provider))
        .run(&mut pipeline_ctx)
        .await?;
    // chat:processing 收尾心跳：Pipeline 跑完，即将进入"落库 + emit chat:start"阶段。
    crate::harness::r#loop::emitter::emit_ser(
        env.emitter.as_ref(),
        "chat:processing",
        &crate::infra::protocol::ChatProcessingPayload {
            conversation_id: conv_id.clone(),
            stage: "pipeline",
            message: "上下文处理完成".into(),
            progress: None,
        },
    );

    // --- ③ 可观测化：上下文组成聚合 + 跨回合 miss 归因基线 ---
    // anatomy 取 Pipeline 终态（Model-visible 口径——Memory/TokenWindow/Modal
    // 裁剪后终值）；基线查上一回合 context_breakdown（此刻本回合事件尚未落库，
    // last-wins 必是上回合），warn-only：查不到/坏 JSON 降级无基线（归因走
    // first_request，诚实降级不阻塞对话）。
    let prev_baseline = match repo::session_event::last_breakdown_payload(pool, &conv_id).await {
        Ok(Some(json)) => crate::harness::r#loop::turn_cost::PrevBaseline::from_payload(&json),
        Ok(None) => None,
        Err(e) => {
            tracing::warn!(
                target: "ice_paw.chat",
                "读取上回合 context_breakdown 基线失败（降级无基线）: {e}"
            );
            None
        }
    };
    let context_anatomy = crate::harness::r#loop::turn_cost::ContextAnatomyInput::from_anatomy(
        crate::context::anatomy::build_anatomy(&pipeline_ctx),
        prev_baseline,
    );

    // 摘要注入事件（前端暂未 listen，保留面向未来）
    if let Some(event) = pipeline_ctx.summary_event {
        crate::harness::r#loop::emitter::emit_ser(
            env.emitter.as_ref(),
            "chat:summary-injected",
            &event,
        );
    }

    let mut assembled = AssembledContext {
        messages: pipeline_ctx.messages,
    };

    // --- Pipeline 成功 → 落库（用户消息 + 分页块 + assistant 占位） ---
    // 全部 DB 写入推迟到此刻：前置任一失败都不落任何行，无孤儿用户消息。
    // 回填 content_blocks：用适配前的原始 persist_blocks（含原图 + 附件卡片/正文）。
    // 视觉适配只改发给 LLM 的 messages，不改用户落库内容——历史回看须保留用户真实发送的图片。
    let blocks_json = serde_json::to_string(&persist_blocks).unwrap_or_else(|_| "[]".into());
    // 本 turn 的事件上下文（守卫外声明：turn_context / 钩子事件两处下游复用——
    // 频道消费回合跳过用户侧落库，但回合级快照照发）。
    let ev = EventCtx::new(&conv_id, &user_msg_id, &agent.id);
    // 频道消费回合（pre_materialized，C8 两步拆分的第二步）：用户侧行与事件已由
    // 发送入口（chat_cmd 频道分支）先行落库——此处重复 INSERT 会 PK 冲突、重复
    // user_message 事件污染对账平面，整块跳过。assistant 占位行照常创建；query
    // 仍取触发内容（HistoryStage 已能读到物化行，llm_blocks 只装事实简报防双计）。
    if !pre_materialized {
        repo::message::create(
            pool,
            &user_msg_id,
            &NewMessage {
                conversation_id: conv_id.clone(),
                role: "user".into(),
                content: content_text.clone(),
                token_count: None,
                error: None,
                model: None,
            },
        )
        .await?;
        repo::message::update_content_blocks(pool, &user_msg_id, &blocks_json).await?;
        // 大附件分页块：消息行已存在（FK 父满足）。幂等：先清旧再批量插。
        if !attach_db_inputs.is_empty() {
            repo::message_attachment::delete_by_message(pool, &user_msg_id).await?;
            repo::message_attachment::insert_batch(pool, &user_msg_id, &attach_db_inputs).await?;
        }
        // Phase B 视觉候选文件字节（扫描件等，文本提取为空）：同批写入。
        if !attach_file_inputs.is_empty() {
            repo::message_attachment_file::delete_by_message(pool, &user_msg_id).await?;
            repo::message_attachment_file::insert_batch(pool, &user_msg_id, &attach_file_inputs)
                .await?;
        }
        // MA-3 来件元数据（update_content_blocks 同款二段写；普通回合 None 零开销）。
        if let Some(meta) = incoming_source.as_ref() {
            if let Ok(json) = serde_json::to_string(meta) {
                repo::message::set_incoming_source(pool, &user_msg_id, &json).await?;
            }
        }

        // --- session_events 影子写入（Phase 0）：turn 用户侧事实 ---
        event_log::log_user_message(
            pool,
            &ev,
            &user_msg_id,
            &content_text,
            &persist_blocks,
            incoming_source.as_ref(),
        )
        .await;
        // 附件留存事实——仅元信息（正文在 messages/分页表，字节在 files 表；防三重冗余）。
        if !attach_db_inputs.is_empty() {
            event_log::log_attachment_stored(
                pool,
                &ev,
                &user_msg_id,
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
                &user_msg_id,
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
    }

    let asst_msg_id = Uuid::new_v4().to_string();
    // 助手消息的 model 字段使用 override（若有），否则回退 Agent 默认 model。
    let effective_model = model_override
        .clone()
        .unwrap_or_else(|| agent.model.clone());
    // 频道成员回合：执行成员 id（行侧 sender 出生打标——见 LoopConfig 同名字段
    // 注释；1v1 回合 None 直过零开销）。须在下方 chat:start emit **之前**落库，
    // 外部回合分支触发的 loadMessages 第一时间带身份。
    let sender_agent_id = (conv.kind == "channel").then(|| agent.id.clone());
    repo::message::create(
        pool,
        &asst_msg_id,
        &NewMessage {
            conversation_id: conv_id.clone(),
            role: "assistant".into(),
            content: String::new(),
            token_count: None,
            error: None,
            model: Some(effective_model.clone()),
        },
    )
    .await?;
    if let Some(sid) = &sender_agent_id {
        if let Err(e) = repo::message::set_sender_agent(pool, &asst_msg_id, sid).await {
            // 打标失败不阻塞回合：sweep 的 IS NULL 兜底仍会在回合结束补上
            tracing::warn!(target: "ice_paw.session_runner", conv = %conv_id, "频道占位行 sender 出生打标失败: {e}");
        }
    }

    // --- emit chat:start（cancel_token 已由调用方注册） ---
    // 含附件时把 materialize 后的 content_blocks 带给前端，patch 乐观用户消息。
    // S6：emit 经 LoopEmitter（失败实现内 warn，不再向上传播——原 `?` 只因
    // tauri emit 返回 Result；事件发不出去不应让已落库的回合整体失败）。
    crate::harness::r#loop::emitter::emit_ser(
        env.emitter.as_ref(),
        "chat:start",
        &crate::infra::protocol::ChatStartPayload {
            conversation_id: conv_id.clone(),
            user_message_id: user_msg_id.clone(),
            assistant_message_id: asst_msg_id.clone(),
            user_content_blocks: if emit_user_blocks {
                Some(blocks_json.clone())
            } else {
                None
            },
        },
    );

    // --- 预算（轮数/预算两维度均纯软护栏——触顶只提醒不硬停不续期；
    //     例外：ephemeral worker 无人监督回合预算硬熔断，批 P1-4/Q1 拍板） ---
    let tool_max_rounds = agent.tool_max_rounds();
    let agent_max_tokens = agent.max_total_tokens();
    let budget_max_tokens = agent_max_tokens.unwrap_or_else(|| {
        // context_window = 0 视为未设置（脏值 → 0×3=0 预算 = 每轮触顶的隐性
        // 炸弹；filter 掉走默认表兜底）
        let window = agent
            .context_window
            .filter(|v| *v > 0)
            .map(|v| v as usize)
            .or_else(|| {
                crate::harness::capabilities::context_window(
                    &agent.provider,
                    &agent.model,
                    agent.model_profile_id.as_deref(),
                )
            })
            .unwrap_or(128_000);
        window.saturating_mul(3)
    });

    // 回合起点披露预算构成（撞顶排障取证：0.9.x 用户报告「经常撞循环上限需
    // 人工继续」——终止文案只有数字，配置从哪来（agent 行窗口值 / 默认表 /
    // 显式上限）只有这条日志能回答）。纯软护栏（2026-10-30）：预算无续期。
    tracing::info!(
        target: "ice_paw.chat",
        window_source = if agent.context_window.filter(|v| *v > 0).is_some() { "agent_row" } else { "registry_default" },
        context_window = agent.context_window.filter(|v| *v > 0).map(|v| v as usize).unwrap_or_else(|| 128_000),
        budget_cap = budget_max_tokens,
        tool_rounds_cap = tool_max_rounds.unwrap_or(50),
        "回合预算配置（3× 窗口 model-aware；纯软护栏——预算触顶只提醒不硬停不续期）"
    );

    // 单轮输出上限：agent.max_tokens 与模型策展表取 max（只抬不降）。
    // 公式抽至 loop::fallback::effective_output_cap 共用（降级链换档后按新模型重算）。
    let effective_max_tokens = crate::harness::r#loop::fallback::effective_output_cap(
        agent.max_tokens,
        &agent.provider,
        &agent.model,
        agent.model_profile_id.as_deref(),
    );

    // --- 工具组装：全局注册表快照（boot 时已启动全部 server） ---
    // 默认全开：所有已注册工具（内置 + 全局/per_agent MCP server，含平台元工具）
    // 对每个 agent 可用。per_agent server 的 workspace 后台异步绑定，不阻塞。
    //
    // ②-3：`enabled_tools` 旋钮真生效——非空名单 = 收窄快照到名单 ∪ 平台元工具；
    // 空/缺 = 全开（不变）。名单来自 DB 行（出生 yaml 的 enabled_tools 经
    // apply_to_row 覆盖进 row，此处读行即生效值）。
    //
    // tool_scopes（2026-09-12 工具集权限控制批）：组选择三态
    // （group:<组键> / server:<server id> / 裸工具名），与 enabled_tools **串联**
    // ——先 scopes 后名单（交集）。与 enabled_tools 同读 DB 行（yaml 活行经
    // apply_to_row 遮蔽）；写通道 set_agent_tool_scopes 双写 yaml+列（镜像不变式）。
    let tool_registry = if tools_enabled {
        let allow: Option<Vec<String>> = agent
            .enabled_tools
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok());
        let scopes: Vec<String> = agent
            .tool_scopes
            .as_deref()
            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
            .unwrap_or_default();
        let mut snap = env.global_registry.snapshot().await;
        // read_reference（@ 引用钻取）仅 1v1 会话：引用快照只在 1v1 用户 @
        // 时物化，频道 @ 是纯寻址（C9）不产快照、委派子会话无用户 @——这两类
        // 会话调用结构性必败「该会话未被当前对话引用过」，模型却看得到工具
        // 就会去试（2026-09-11 四轮生产实案：频道成员被 @ 唤醒后困惑「没读到
        // @ 我的那段」，反复调它 hunting 原文两连败）。与 delegate/relay 同闸
        // 收口——频道内共享流本身就是全量视野，无需钻取通道。
        if conv.kind != "chat" {
            snap.remove("read_reference");
            // search_conversations：委派子会话不给跨会话检索——信息沙箱语义
            // （子 agent 只见父给的任务，跨会话正文检索会绕空沙箱）。频道成员
            // 保留（检索范围已收窄为同项目 + 自己散落，频道恰是共享流上下文）。
            // 2026-10-08 随 search 边界收窄批。
            if conv.kind == "delegation" {
                snap.remove("search_conversations");
            }
        }
        // tool_scopes 过滤：组/Server/裸名三态命中 ∨ 平台元工具恒保留（与
        // enabled_tools 同语义）。死条目（对快照零命中）warn 可见——生产实案
        // 3 个 agent 白名单里的 read_kb 不存在（真名 read_kb_document），
        // **权限假象比缺工具危险**；server 条目零命中含「已删除或已禁用」两因。
        if !scopes.is_empty() {
            let inventory: Vec<(String, Option<String>)> = snap
                .values()
                .map(|c| (c.name().to_string(), c.server_config_id().map(String::from)))
                .collect();
            let dead = crate::harness::mcp::tool_scopes::dead_scope_entries(&scopes, &inventory);
            if !dead.is_empty() {
                tracing::warn!(
                    target: "ice_paw.chat",
                    "工具集范围死条目: agent={} 条目 [{}] 对当前工具快照零命中\
                     （组键不存在 / 工具名拼错 / server 已删除或已禁用）",
                    agent.id,
                    dead.join(", ")
                );
            }
            let before = snap.len();
            snap = filter_tools_by_scopes(snap, &scopes);
            tracing::info!(
                target: "ice_paw.chat",
                "工具集范围生效: agent={} scopes {} 项 [{}] → 保留 {} / 裁掉 {}",
                agent.id,
                scopes.len(),
                scopes.join(", "),
                snap.len(),
                before - snap.len()
            );
        }
        // 治「看不见」：收窄生效时披露被裁名单（排障第一线索——2026-08-31 生产
        // 实案：旧白名单升级激活致工具静默缺失，无任何日志线索两轮才定位）。
        // 每回合一条、名单稳定时内容恒定，低噪；配 L2「状态上屏」哲学非 L3。
        if let Some(list) = allow.as_deref().filter(|v| !v.is_empty()) {
            let dropped: Vec<&str> = snap
                .keys()
                .map(String::as_str)
                .filter(|n| !list.iter().any(|a| a == n) && !PLATFORM_TOOLS.contains(n))
                .collect();
            tracing::info!(
                target: "ice_paw.chat",
                "工具收窄生效: agent={} 名单 {} 项 → 保留 {} / 裁掉 {} [{}]",
                agent.id,
                list.len(),
                snap.len() - dropped.len(),
                dropped.len(),
                dropped.join(", ")
            );
        }
        let snap = filter_tools_by_allowlist(snap, allow.as_deref());
        let reg = McpRegistry::from_map(snap);

        // MA-1：delegate 工具仅 1v1 用户会话（kind='chat'）。全局注册表不含此
        // 工具（register_builtin 不注入），组装期按 kind 决定：delegation 子会话
        // 拿不到它 → 委派深度=1 的结构性护栏（接收方不能二次委派，「A委派B、
        // B委派回A」的乒乓球在结构上不可能）。频道成员仅响应用户 @ 点名，
        // 不注册二次委派；Router 由独立引擎完成任务分派，成员回复不触发接力。
        // MA-3：relay 两工具仅 1v1 会话（kind='chat'）——delegation 子会话拿不到
        // 跨会话投递（防侧信道绕过委派深度护栏；委派要回话走 tool_result）；频道
        // 也不给（design §9 v1 边界：频道内不做跨会话投递，成员协作走共享流本身）。
        if conv.kind == "chat" {
            reg.register(Arc::new(crate::harness::mcp::delegate::DelegateTool))
                .await;
            // 异步委派变体（Phase 2 批 P2-1）：start 受理即回执+完成自动回投；
            // stop 取消级联。同 chat 闸（delegation 子会话拿不到 → 深度闸不变）。
            reg.register(Arc::new(
                crate::harness::mcp::delegate_async::StartDelegateTool,
            ))
            .await;
            reg.register(Arc::new(
                crate::harness::mcp::delegate_async::StopDelegateTool,
            ))
            .await;
            // 临时 Worker 原语（Router 化 Phase 1 批 P1-2）：与 delegate 同闸——
            // worker 子会话（kind='worker'）/委派子会话拿不到它 = 深度闸结构性
            // 成立（「外包不能再雇外包」）。⚠️ 勿加入 PLATFORM_TOOLS（收窄恒
            // 保留名单会击穿深度闸，见 worker_tools.rs 模块头）。
            reg.register(Arc::new(crate::harness::mcp::worker_tools::SpawnWorkerTool))
                .await;
            reg.register(Arc::new(crate::harness::mcp::relay::SendToSessionTool))
                .await;
            reg.register(Arc::new(crate::harness::mcp::relay::ListConversationsTool))
                .await;
            // 定时任务三件（0.9.3，Always + 后治理——见 task_tools.rs 模块头）：
            // 同 chat-only 闸（委派子会话不给持久化副作用出口）
            reg.register(Arc::new(
                crate::harness::mcp::task_tools::ListScheduledTasksTool,
            ))
            .await;
            reg.register(Arc::new(
                crate::harness::mcp::task_tools::CreateScheduledTaskTool,
            ))
            .await;
            reg.register(Arc::new(
                crate::harness::mcp::task_tools::UpdateScheduledTaskTool,
            ))
            .await;
            reg.register(Arc::new(
                crate::harness::mcp::task_tools::DeleteScheduledTaskTool,
            ))
            .await;
        }
        // 用户选择卡（2026-09-30）：回合内人机决策点。P2.5（2026-11-13）扩至
        // 任务会话（delegation/worker）——「需要你」区的信号源：worker 卡住
        // 等人回答比 agent 瞎猜好（DSH person-first：面板置顶提醒用户进去作答，
        // AskUserCard 常驻等待无超时）；频道仍不注册（多成员语义 v1 未定）。
        // 定时任务/MA-3 消费回合在工具内按数据判定拒绝（unattended_rejection）。
        if matches!(conv.kind.as_str(), "chat" | "delegation" | "worker") {
            reg.register(Arc::new(crate::harness::mcp::ask_user_tool::AskUserTool))
                .await;
        }

        // 回合预检：复活 Failed 的启用 server（UE5 编辑器重开实案——懒重启只救
        // Running 假死，Failed 后无任何自动拉起路径，用户被迫去设置页点保存）。
        // 内含 30s 节流（与调用期懒重启共用），无 Failed 零成本；不阻塞——复活
        // 是尽力而为，本回合赶不上就下回合（调用期家族错误如实披露）。
        {
            let mgr = Arc::clone(&env.mcp_manager);
            let reg2 = Arc::clone(&env.global_registry);
            tauri::async_runtime::spawn(async move {
                mgr.revive_failed(&reg2).await;
            });
        }

        // 后台异步绑定 per_agent server workspace（不阻塞消息发送）
        if let Some(workspace) = agent.workspace_path.as_deref() {
            let mcp_configs = repo::mcp_server::list_all(pool).await.unwrap_or_else(|e| {
                tracing::warn!(target: "ice_paw.chat", "加载 MCP server 配置失败: {e}");
                Vec::new()
            });
            let mgr = Arc::clone(&env.mcp_manager);
            let reg = Arc::clone(&env.global_registry);
            let ws = workspace.to_string();
            tokio::spawn(async move {
                for cfg in mcp_configs
                    .iter()
                    .filter(|c| c.enabled && c.scope == "per_agent")
                {
                    mgr.rebind_workspace_if_needed(&cfg.id, &ws, &reg).await;
                }
            });
        }
        reg
    } else {
        McpRegistry::new()
    };

    // --- session_events：turn_context 快照 ---
    // 「模型用什么模型/看到什么工具/什么预算」——Phase 1 解释行为差异的锚点。
    {
        let tool_names: Vec<String> = tool_registry
            .list_tool_defs()
            .await
            .iter()
            .take(50)
            .map(|d| d.name.clone())
            .collect();
        event_log::log_turn_context(
            pool,
            &ev,
            &event_log::TurnContextPayload {
                v: 1,
                provider: agent.provider.clone(),
                effective_model: effective_model.clone(),
                model_override: model_override.clone(),
                tools_enabled,
                tool_names,
                temperature: Some(agent.temperature),
                max_tokens: Some(effective_max_tokens as i64),
                tool_max_rounds,
                budget_max_tokens: Some(budget_max_tokens as u64),
                context_window: Some(context_window as i64),
            },
        )
        .await;
    }

    // --- 钩子：ConversationStart（对话开始，inject_prompt 追加到 system_prompt）---
    // 在 tool_registry 组装完成后、spawn 前执行：注入结果随 messages 进入流式循环。
    if has_actions(&hooks, HookPoint::ConversationStart) {
        let hook_ctx = build_tool_ctx(
            pool,
            conv_id.clone(),
            conv.agent_id.clone(),
            conv.project_id.clone(),
            Some(api_key.clone()),
        )
        .await;
        match run_hooks(
            HookPoint::ConversationStart,
            &hooks,
            &hook_ctx,
            &tool_registry,
        )
        .await
        {
            Ok(outcome) => {
                if let Some(inj) = outcome.injected_prompt {
                    // session-events：钩子注入是模型可见事实（Model-visible means logged）。
                    event_log::log_hook_injected(
                        pool,
                        &ev,
                        &event_log::HookInjectedPayload {
                            v: 1,
                            point: "conversation_start".into(),
                            prompt: inj.clone(),
                        },
                    )
                    .await;
                    inject_into_system(&mut assembled.messages, &inj);
                }
            }
            Err(e) => tracing::warn!(
                target: "ice_paw.hooks",
                "ConversationStart 钩子执行失败（忽略）: {}", e
            ),
        }
    }

    // --- spawn 流式循环 + 完成信号 ---
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<TurnSummary>();
    spawn_stream_loop(StreamLoopInput {
        emitter: env.emitter.clone(),
        tool_app: env.tool_app.clone(),
        pool: pool.clone(),
        provider: llm_provider,
        eff_vision: crate::harness::capabilities::effective_vision(
            agent.supports_vision,
            &agent.provider,
            &agent.model,
            agent.model_profile_id.as_deref(),
        ),
        api_key,
        messages: assembled.messages,
        temperature: agent.temperature,
        max_tokens: effective_max_tokens,
        cancel_token,
        conv_id,
        user_msg_id,
        asst_msg_id,
        tools_enabled,
        query: Some(relevance),
        call_history: tool_call_history,
        model_override,
        asst_model: Some(effective_model),
        tool_max_rounds,
        budget_max_tokens,
        hard_budget,
        auth_registry: env.auth_registry.clone(),
        // conv_id 已 move 进上方字段，这里用 conv.id（同一值）取会话记忆
        auth_session: env
            .auth_sessions
            .session_for(&conv.id)
            .with_turn_tool_grants(turn_tool_grants),
        tool_registry,
        // 事件 actor 与工具上下文的 agent 归属 = **执行成员**：频道回合的执行
        // 者 ≠ 会话行 agent_id（那是统筹者投影）——此前取行值致频道回合的
        // assistant_message / tool_execution 事件 actor 恒为统筹者、轨迹归因
        // 失真（2026-09-11 四轮实案取证在案）；1v1 两者恒等，行为零变化。
        agent_id: agent.id.clone(),
        sender_name,
        sender_agent_id,
        project_id: conv.project_id.clone(),
        hooks,
        fallback,
        context_anatomy,
        done_tx: Some(done_tx),
    });
    Ok(done_rx)
}

/// 从事件日志读取本 turn 终态（完成信号的数据源，见模块注释）。
///
/// 查不到 `turn_ended`（异常退出）/查询失败/payload 损坏 → 诚实的降级摘要
/// （finish_reason="aborted"、空正文、明确 error），不得误报为用户主动停止。
pub(crate) async fn read_turn_outcome(
    pool: &SqlitePool,
    conv_id: &str,
    turn_id: &str,
) -> TurnSummary {
    let fallback = |error: String| TurnSummary {
        finish_reason: "aborted".into(),
        error: Some(crate::infra::strings::mask_credentials(&error)),
        final_text: String::new(),
        rounds: 0,
        usage: None,
    };
    // turn_ended 先于 unregister 落库（event_log 硬规则）→ stream_loop 返回时必在库。
    let row: Option<(i64, Option<String>, String)> = match sqlx::query_as(
        "SELECT seq, message_id, payload FROM session_events \
         WHERE session_id = ? AND turn_id = ? AND kind = 'turn_ended' \
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(conv_id)
    .bind(turn_id)
    .fetch_optional(pool)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(target: "ice_paw.session_runner", "读取 turn_ended 失败: {e}");
            return fallback(format!("无法确认回合终态：读取终态记录失败：{e}"));
        }
    };
    let Some((ended_seq, message_id, payload_json)) = row else {
        tracing::warn!(
            target: "ice_paw.session_runner",
            "turn 无 turn_ended 事件（异常退出路径），降级为 aborted: conv={conv_id} turn={turn_id}"
        );
        return fallback("无法确认回合终态：未找到 turn_ended 记录，回合可能异常中断。".into());
    };
    let payload = match serde_json::from_str::<event_log::TurnEndedPayload>(&payload_json) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(target: "ice_paw.session_runner", "turn_ended payload 解析失败: {e}");
            return fallback(format!("无法确认回合终态：终态记录格式无效：{e}"));
        }
    };
    // 成功回合可能含历史错误/恢复记录；不将已恢复的错误重新定为最终失败。
    // abort 同时用于用户停止与 provider/持久化错误，必须结合本回合错误事实区分。
    let mut error = if crate::harness::mcp::delegate::is_normal_completion(&payload.termination) {
        None
    } else {
        read_terminal_message_error(pool, conv_id, turn_id, ended_seq).await
    };
    let final_text = match &message_id {
        Some(id) => {
            match sqlx::query_scalar::<_, String>("SELECT content FROM messages WHERE id = ?")
                .bind(id)
                .fetch_optional(pool)
                .await
            {
                Ok(text) => text.unwrap_or_default(),
                Err(e) => {
                    let detail =
                        crate::infra::strings::mask_credentials(&format!("读取回合结果失败：{e}"));
                    tracing::warn!(target: "ice_paw.session_runner", conv = conv_id,
                    turn = turn_id, error = %detail, "无法读取最终消息正文");
                    // 正文读取失败不能伪装成合法空回复；已有终态错误保留原始归因。
                    error.get_or_insert(detail);
                    String::new()
                }
            }
        }
        None => String::new(),
    };
    TurnSummary {
        finish_reason: payload.termination,
        error,
        final_text,
        rounds: payload.rounds,
        usage: payload.usage,
    }
}

/// 只读同会话、同回合且发生于本次结束之前的最后错误；查询或解析失败保持诚实。
async fn read_terminal_message_error(
    pool: &SqlitePool,
    conv_id: &str,
    turn_id: &str,
    ended_seq: i64,
) -> Option<String> {
    let row = sqlx::query_scalar::<_, String>(
        "SELECT payload FROM session_events \
         WHERE session_id = ? AND turn_id = ? AND kind = 'message_error' AND seq <= ? \
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(conv_id)
    .bind(turn_id)
    .bind(ended_seq)
    .fetch_optional(pool)
    .await;
    let error = match row {
        Ok(None) => return None,
        Ok(Some(json)) => match serde_json::from_str::<event_log::MessageErrorPayload>(&json) {
            Ok(payload) if !payload.error.trim().is_empty() => payload.error,
            Ok(payload) => format!("回合记录了 {} 错误，但缺少错误详情。", payload.kind),
            Err(e) => format!("无法确认回合错误原因：message_error 记录格式无效：{e}"),
        },
        Err(e) => format!("无法确认回合错误原因：读取 message_error 记录失败：{e}"),
    };
    Some(crate::infra::strings::mask_credentials(&error))
}

/// `spawn_stream_loop` 的入参收拢（S4）：编排层（[`run_agent_turn`]）分散收集的
/// 各 Tauri State / 输入一次性成袋传递，消除 26 参数超长签名与
/// `#[allow(clippy::too_many_arguments)]`。字段与原形参平移；进入循环后的语义
/// 分组见 `LoopConfig` 的注释段与 `LoopContext` 的运行时件。
pub(crate) struct StreamLoopInput {
    /// 对外进度事件出口（S6：Tauri 世界 → 循环抽象世界的转换已在 TurnEnv 完成，
    /// 此处只透传；spawn 内的 RAII 守卫复用其 on_loop_exit 注销 ChatState）。
    pub emitter: Arc<dyn crate::harness::r#loop::emitter::LoopEmitter>,
    /// 工具上下文注入用真句柄（生产 `Some(app)`；测试 `None`）。
    pub tool_app: Option<AppHandle>,
    pub pool: SqlitePool,
    pub provider: Arc<dyn LlmProvider>,
    /// **回合起点档位**的有效视觉能力（2026-10-26 工具返图落库/LLM 分家）：
    /// run_agent_turn 侧算好传入（spawn 内无 agent 行）。进 `RuntimeModel`——
    /// 它是档位属性，降级链换档后由 `loop::fallback::apply_model_tier` 按新档位更新。
    pub eff_vision: bool,
    pub api_key: String,
    pub messages: Vec<crate::infra::protocol::ChatMessage>,
    pub temperature: f64,
    pub max_tokens: i32,
    pub cancel_token: CancellationToken,
    pub conv_id: String,
    pub user_msg_id: String,
    pub asst_msg_id: String,
    pub tools_enabled: bool,
    pub query: Option<String>,
    pub call_history: Vec<String>,
    pub model_override: Option<String>,
    pub asst_model: Option<String>,
    pub tool_max_rounds: Option<u32>,
    pub budget_max_tokens: usize,
    /// 无人监督回合的预算硬熔断开关（批 P1-4，Q1 拍板；run_agent_turn 从 agent
    /// 行的 agent_kind 判定后传入——spawn_stream_loop 内只有 agent_id 拿不到行）。
    /// 详见 budget.rs LoopBudget::hard_budget 注释。
    pub hard_budget: bool,
    pub auth_registry: ToolAuthRegistry,
    /// L0：本会话的授权记忆（run_agent_turn 从 AuthSessionRegistry 取好传入——
    /// 同一 conversation 跨回合共享同表）
    pub auth_session: crate::harness::authority::PathAuthSession,
    pub tool_registry: McpRegistry,
    pub agent_id: String,
    /// 频道回合执行成员名字快照（C10 双轨 sender 事件侧的数据源；1v1 None）。
    pub sender_name: Option<String>,
    /// 频道回合执行成员 id（C10 双轨 sender 行侧——loop_engine 多轮占位出生
    /// 打标的数据源；1v1 None）。
    pub sender_agent_id: Option<String>,
    pub project_id: Option<String>,
    pub hooks: HookConfig,
    /// 降级链（B2-S2）：透传进 LoopContext，换档发生在 stream_with_retry 重试现场
    pub fallback: crate::harness::r#loop::fallback::FallbackPlan,
    /// ③ 可观测化：Pipeline 终态 anatomy + 跨回合基线（进 LoopConfig → turn_cost）
    pub context_anatomy: crate::harness::r#loop::turn_cost::ContextAnatomyInput,
    pub done_tx: Option<tokio::sync::oneshot::Sender<TurnSummary>>,
}

/// spawn LLM 流式协程，把编排结果交给 `harness::loop_engine::stream_loop`。
///
/// MA-1 从 `commands/chat_cmd.rs` 迁入（唯一调用方是 [`run_agent_turn`]），并新增
/// `done_tx` 完成信号：循环退出后从事件日志读取 [`TurnSummary`] 发送。接收方已
/// drop（用户路径不关心结果）时 send 失败，静默忽略。
pub(crate) fn spawn_stream_loop(input: StreamLoopInput) {
    // 解构还原原形参：函数体零改动（S4 仅收袋，不改行为）。
    let StreamLoopInput {
        emitter,
        tool_app,
        pool,
        provider,
        eff_vision,
        api_key,
        messages,
        temperature,
        max_tokens,
        cancel_token,
        conv_id,
        user_msg_id,
        asst_msg_id,
        tools_enabled,
        query,
        call_history,
        model_override,
        asst_model,
        tool_max_rounds,
        budget_max_tokens,
        hard_budget,
        auth_registry,
        auth_session,
        tool_registry,
        agent_id,
        sender_name,
        sender_agent_id,
        project_id,
        hooks,
        fallback,
        context_anatomy,
        done_tx,
    } = input;
    tokio::spawn(async move {
        // ★ RAII Drop 守卫：无论此任务如何退出（正常完成 / panic / runtime 关闭时被 drop），
        // 都保证注销 ChatState 中的 cancel_token。这消除了 scopeguard disarm 后
        // 唯一清理路径失效的风险——之前若 stream_loop panic 或 runtime 关闭时 future 被
        // drop 而未执行到 finalize_* → cleanup → unregister，token 永久残留导致会话卡死。
        // S6：经 LoopEmitter::on_loop_exit（TauriEmitter 实现内注销；与 cleanup() 双保险，
        // unregister 幂等）。
        let _cleanup_guard = scopeguard::guard((), {
            let emitter = emitter.clone();
            move |_| emitter.on_loop_exit()
        });

        // tool_registry 由 run_agent_turn 组装（global server + per-agent server），直接使用
        let mut observable = crate::harness::observable::RoundState::default();
        let budget = LoopBudget {
            max_tool_rounds: tool_max_rounds.unwrap_or(LoopBudget::default().max_tool_rounds),
            max_total_tokens: budget_max_tokens,
            // 硬熔断分叉（批 P1-4，Q1 拍板）：用户在场的会话回合维持纯软护栏
            // （2026-10-30）语义不变；ephemeral worker 无人盯着、静默烧用户 key，
            // 预算触顶即终止（worker 的 max_total_tokens 出生随 spec 落 extra_params，
            // 经 budget_max_tokens 解析自然生效为硬帽）。
            hard_budget,
            ..LoopBudget::default()
        };

        // A2-3: 使用共享的工具授权注册表（与 lib.rs install_listener 同一个实例）
        // 这样前端 chat:tool-auth-response 事件能匹配到正确的 oneshot sender。
        let auth_registry = auth_registry;
        // L0（2026-09-03）：会话级授权记忆从「每轮新建」升为按 conversation 持久——
        // 用户批过的「此工具/此目录」跨轮兑现，app 重启即清（AuthSessionRegistry
        // 管理生命周期；委派预授权 seed 也落在同一张表）。session 句柄由
        // run_agent_turn 从 registry 取好经 StreamLoopInput 传入（跨回合共享同表）。
        let auth_session = auth_session;
        // A2-3: 路径白名单配置（当前为空 → 全部走 Confirm 流程）
        let whitelist = crate::harness::authority::PathWhitelistConfig::default();

        // A6/S4: LoopConfig(不可变配置) + LoopContext(配置 + 可变运行时件 + 可变消息缓冲)
        // B2-S1: 模型档位单独成 RuntimeModel（降级链换档时可变），经 new 平铺进 LoopContext
        let runtime_model = crate::harness::loop_engine::RuntimeModel {
            provider,
            api_key,
            model: model_override,
            asst_model,
            max_tokens,
            eff_vision,
        };
        let config = crate::harness::loop_engine::LoopConfig {
            conv_id: conv_id.clone(),
            asst_msg_id,
            user_msg_id,
            agent_id,
            sender_agent_name: sender_name,
            sender_agent_id,
            project_id,
            emitter,
            tool_app,
            pool,
            temperature,
            tool_registry,
            tools_enabled,
            whitelist,
            cancel: cancel_token,
            budget,
            query,
            call_history,
            hooks,
            context_anatomy,
        };
        let mut ctx = crate::harness::loop_engine::LoopContext::new(
            config,
            runtime_model,
            auth_registry,
            auth_session,
            messages,
            fallback,
        );
        crate::harness::loop_engine::stream_loop(&mut ctx, &mut observable).await;
        // W2.4: emit final round-state after stream_loop completes（S6 起经 LoopEmitter，
        // 与循环内的中间发射同一出口）
        crate::harness::r#loop::events::emit_intermediate_round_state(
            ctx.emitter.as_ref(),
            &ctx.conv_id,
            &observable,
        );
        // A Router may resume the child immediately after receiving done. Finish
        // the old turn's final cleanup before exposing that completion signal,
        // so it cannot unregister the newly admitted continuation.
        drop(_cleanup_guard);
        // MA-1 完成信号：从事件日志读取终态后送达委派方（见模块注释）。
        if let Some(tx) = done_tx {
            let summary = read_turn_outcome(&ctx.pool, &ctx.conv_id, &ctx.user_msg_id).await;
            let _ = tx.send(summary);
        }
    });
}

/// 把钩子注入的 prompt 追加到 system 消息（无 system 则创建）。
///
/// 从 `commands/chat_cmd.rs` 迁入（唯一调用方是本模块的 ConversationStart 钩子段）。
pub(crate) fn inject_into_system(
    messages: &mut Vec<crate::infra::protocol::ChatMessage>,
    injected: &str,
) {
    if let Some(sys_msg) = messages.iter_mut().find(|m| m.role == "system") {
        sys_msg
            .content
            .push(ContentBlock::text(injected.to_string()));
    } else {
        messages.insert(
            0,
            crate::infra::protocol::ChatMessage::from_text("system", injected),
        );
    }
}

/// 平台元工具（`propose_config_change` / `read_agent_config` / `delegate_to_agent` /
/// `send_message_to_session` / `list_conversations`）恒保留：它们是平台能力而非
/// 领域工具，收窄不应切断 agent 的自我配置、委派与跨会话通讯（delegate /
/// send / list 在组装期按 conv.kind 注册，filter 兜底全局注册表可能含它们的
/// 场景）。模块级：组装期收窄披露日志与 filter 共用同一份名单。
///
/// Y4（2026-10-26）：本常量是平台元工具名单的**单一真相源**——`pub` 供
/// `commands::mcp_cmd::list_builtin_tools` 以 `is_platform` 字段透出，前端
/// 从该出口读取，不再手抄镜像名单（旧「两处同步」不变式随之退役）。
pub const PLATFORM_TOOLS: &[&str] = &[
    "propose_config_change",
    // 实体引用脱敏只读（2026-10-08 接线）：propose_config_change 的 description
    // 指路 list_model_profiles——不恒保留则「指路但路被 tool_scopes 拆」，
    // agent 被逼退回 __SLOT__ 手填路径
    "list_model_profiles",
    "read_agent_config",
    "delegate_to_agent",
    "send_message_to_session",
    "list_conversations",
    "list_scheduled_tasks",
    "create_scheduled_task",
    "update_scheduled_task",
    "delete_scheduled_task",
    // 向用户提问（2026-09-30）：沟通通道非能力面——收窄不断「问用户」
    "ask_user",
];

/// ②-3：enabled_tools 名单过滤（纯函数）——非空名单 = 名单 ∪ 平台元工具；
/// 空 / None = 原样全量（系统约定：空 ≡ 全开，与提案 guard / 出生模板同一判定）。
fn filter_tools_by_allowlist(
    snap: std::collections::HashMap<String, Arc<dyn McpClient>>,
    allow: Option<&[String]>,
) -> std::collections::HashMap<String, Arc<dyn McpClient>> {
    let Some(allow) = allow.filter(|v| !v.is_empty()) else {
        return snap;
    };
    snap.into_iter()
        .filter(|(name, _)| {
            allow.iter().any(|a| a == name) || PLATFORM_TOOLS.contains(&name.as_str())
        })
        .collect()
}

/// tool_scopes 工具集范围过滤（纯函数，2026-09-12 批）——三态命中
/// （组 / server / 裸名，判定见 `mcp::tool_scopes::scope_allows`）∪ 平台元工具；
/// 空 scopes = 原样全量（空 ≡ 全开）。与 enabled_tools 串联（先本函数后名单）。
fn filter_tools_by_scopes(
    snap: std::collections::HashMap<String, Arc<dyn McpClient>>,
    scopes: &[String],
) -> std::collections::HashMap<String, Arc<dyn McpClient>> {
    if scopes.is_empty() {
        return snap;
    }
    snap.into_iter()
        .filter(|(name, client)| {
            PLATFORM_TOOLS.contains(&name.as_str())
                || crate::harness::mcp::tool_scopes::scope_allows(
                    scopes,
                    name,
                    client.server_config_id(),
                )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn router_system_entity_or_audit_stream_cannot_enter_either_turn_entry() {
        use crate::harness::provider::mock::MockProvider;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingEmitter(AtomicUsize);
        impl crate::harness::r#loop::emitter::LoopEmitter for CountingEmitter {
            fn emit(&self, _: &str, _: serde_json::Value) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let pool = outcome_pool().await;
        let agent = repo::agent::get_by_id(&pool, "a1").await.unwrap();
        let conv = repo::conversation::get_by_id(&pool, "conv-a").await.unwrap();
        let provider = Arc::new(MockProvider::normal("mock"));
        let emitter = Arc::new(CountingEmitter(AtomicUsize::new(0)));
        let routes = ReadRouteRegistry::new();
        let env = TurnEnv {
            emitter: emitter.clone(),
            tool_app: None,
            pool: pool.clone(),
            route_registry: &routes,
            chat_state: Default::default(),
            global_registry: Arc::new(McpRegistry::new()),
            mcp_manager: Arc::new(McpServerManager::new()),
            auth_registry: ToolAuthRegistry::new(),
            auth_sessions: Default::default(),
        };
        for (agent_kind, conversation_kind) in [("router", "chat"), ("standard", "router")] {
            for grants_entry in [false, true] {
                let mut agent = agent.clone();
                agent.agent_kind = agent_kind.into();
                let mut conv = conv.clone();
                conv.kind = conversation_kind.into();
                let input = AgentTurnInput {
                    conv, agent, hooks: Default::default(), word_style_profile: None,
                    provider: provider.clone(), api_key: "test-key-never-used".into(),
                    user_msg_id: Uuid::new_v4().to_string(), content_text: "不能执行此输入".into(),
                    relevance_query: None, llm_blocks: vec![ContentBlock::text("不能执行此输入")],
                    persist_blocks: vec![ContentBlock::text("不能执行此输入")],
                    attach_db_inputs: vec![], attach_file_inputs: vec![], emit_user_blocks: true,
                    incoming_source: None, sender_name: None, pre_materialized: false,
                    tools_enabled: true, model_override: None, cancel_token: CancellationToken::new(),
                    fallback: crate::harness::r#loop::fallback::FallbackPlan::empty(),
                };
                let result = if grants_entry {
                    run_agent_turn_with_tool_grants(&env, input, HashSet::from(["run_command".into()])).await
                } else {
                    run_agent_turn(&env, input).await
                };
                assert!(matches!(result, Err(crate::error::AppError::Validation(ref message)) if message.contains("Router 决策记录为只读")));
            }
        }
        assert_eq!(provider.call_count(), 0);
        assert_eq!(emitter.0.load(Ordering::SeqCst), 0);
        let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages").fetch_one(&pool).await.unwrap();
        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_events").fetch_one(&pool).await.unwrap();
        assert_eq!((messages, events), (0, 0), "rejection precedes user/assistant/event materialization");
    }

    #[tokio::test]
    async fn router_member_tasks_use_hard_budget_without_changing_private_chat_policy() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
            .connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql("CREATE TABLE agents (id TEXT, agent_kind TEXT); CREATE TABLE session_events (session_id TEXT, kind TEXT); INSERT INTO agents VALUES ('router', 'router'), ('person', 'standard');")
            .execute(&pool).await.unwrap();
        assert!(resolve_hard_budget(&pool, "standard", "delegation", Some("router"), "child").await.unwrap());
        assert!(!resolve_hard_budget(&pool, "standard", "delegation", Some("person"), "ordinary").await.unwrap());
        assert!(!resolve_hard_budget(&pool, "standard", "chat", Some("router"), "chat").await.unwrap());
        assert!(resolve_hard_budget(&pool, "standard", "worker", Some("person"), "promoted-worker").await.unwrap());
        sqlx::query("INSERT INTO session_events VALUES ('child', 'router_attachment_access')")
            .execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM agents WHERE id = 'router'").execute(&pool).await.unwrap();
        assert!(resolve_hard_budget(&pool, "standard", "delegation", Some("router"), "child").await.unwrap());
        sqlx::query("DROP TABLE session_events").execute(&pool).await.unwrap();
        assert!(resolve_hard_budget(&pool, "standard", "delegation", Some("router"), "child").await.is_err());
    }

    async fn outcome_pool() -> SqlitePool {
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(":memory:")
            .foreign_keys(true);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        sqlx::migrate!("./src/db/migrations")
            .run(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO agents (id, name, provider, model, api_key_ref) VALUES ('a1', 'a1', 'mock', 'mock', 'a1')")
            .execute(&pool).await.unwrap();
        for conv in ["conv-a", "conv-b"] {
            sqlx::query("INSERT INTO conversations (id, agent_id, title) VALUES (?, 'a1', ?)")
                .bind(conv)
                .bind(conv)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool
    }

    async fn end_outcome_turn(pool: &SqlitePool, conv: &str, turn: &str, termination: &str) {
        event_log::log_turn_ended(
            pool,
            &EventCtx::new(conv, turn, "a1"),
            None,
            &event_log::TurnEndedPayload {
                v: 1,
                termination: termination.into(),
                rounds: 2,
                usage: None,
                user_token_count: None,
            },
        )
        .await;
    }

    #[tokio::test]
    async fn turn_outcome_distinguishes_cancel_from_real_abort_error_and_masks_credentials() {
        let pool = outcome_pool().await;
        end_outcome_turn(&pool, "conv-a", "cancel", "abort").await;
        let cancelled = read_turn_outcome(&pool, "conv-a", "cancel").await;
        assert_eq!(cancelled.finish_reason, "abort");
        assert!(cancelled.error.is_none(), "纯用户停止没有错误事实");

        let ctx = EventCtx::new("conv-a", "failed", "a1");
        event_log::log_message_error(&pool, &ctx, "asst-failed", "network", "earlier failure")
            .await;
        event_log::log_message_error(
            &pool,
            &ctx,
            "asst-failed",
            "auth",
            "鉴权失败 sk-testCredential123 Bearer testCredential456",
        )
        .await;
        end_outcome_turn(&pool, "conv-a", "failed", "abort").await;
        let failed = read_turn_outcome(&pool, "conv-a", "failed").await;
        assert_eq!(
            failed.finish_reason, "abort",
            "只补证据，不改变循环终止语义"
        );
        assert_eq!(failed.rounds, 2);
        assert_eq!(failed.error.as_deref(), Some("鉴权失败 sk-*** Bearer ***"));
        assert!(!failed.error.unwrap().contains("testCredential"));
    }

    #[tokio::test]
    async fn turn_outcome_success_ignores_historical_errors_for_both_provider_terminations() {
        let pool = outcome_pool().await;
        for reason in ["stop", "end_turn"] {
            let ctx = EventCtx::new("conv-a", reason, "a1");
            event_log::log_message_error(
                &pool,
                &ctx,
                "earlier-message",
                "network",
                "recovered error",
            )
            .await;
            end_outcome_turn(&pool, "conv-a", reason, reason).await;
            let summary = read_turn_outcome(&pool, "conv-a", reason).await;
            assert_eq!(summary.finish_reason, reason);
            assert!(summary.error.is_none(), "正常完成不能被已恢复的错误污染");
        }
    }

    #[tokio::test]
    async fn turn_outcome_errors_are_isolated_by_conversation_turn_and_end_sequence() {
        let pool = outcome_pool().await;
        event_log::log_message_error(
            &pool,
            &EventCtx::new("conv-b", "current", "a1"),
            "other-conv",
            "auth",
            "other conversation",
        )
        .await;
        event_log::log_message_error(
            &pool,
            &EventCtx::new("conv-a", "previous", "a1"),
            "other-turn",
            "auth",
            "other turn",
        )
        .await;
        end_outcome_turn(&pool, "conv-a", "current", "abort").await;
        // 延迟/损坏写路径在终态之后追加的错误不属于该次终态判断。
        event_log::log_message_error(
            &pool,
            &EventCtx::new("conv-a", "current", "a1"),
            "late",
            "auth",
            "after terminal event",
        )
        .await;
        let summary = read_turn_outcome(&pool, "conv-a", "current").await;
        assert_eq!(summary.finish_reason, "abort");
        assert!(summary.error.is_none());
    }

    #[tokio::test]
    async fn turn_outcome_missing_corrupt_or_unreadable_terminal_has_explicit_failure() {
        let pool = outcome_pool().await;
        let missing = read_turn_outcome(&pool, "conv-a", "missing").await;
        assert_eq!(missing.finish_reason, "aborted");
        assert!(missing.error.unwrap().contains("未找到 turn_ended"));
        repo::session_event::append(
            &pool,
            "conv-a",
            "turn_ended",
            "system",
            Some("bad-terminal"),
            None,
            "{}",
        )
        .await
        .unwrap();
        let malformed = read_turn_outcome(&pool, "conv-a", "bad-terminal").await;
        assert_eq!(malformed.finish_reason, "aborted");
        assert!(malformed.error.unwrap().contains("终态记录格式无效"));
        pool.close().await;
        let unreadable = read_turn_outcome(&pool, "conv-a", "missing").await;
        assert_eq!(unreadable.finish_reason, "aborted");
        assert!(unreadable.error.unwrap().contains("读取终态记录失败"));
    }

    #[tokio::test]
    async fn turn_outcome_corrupt_error_evidence_is_not_reported_as_user_cancel() {
        let pool = outcome_pool().await;
        repo::session_event::append(
            &pool,
            "conv-a",
            "message_error",
            "system",
            Some("bad-error"),
            None,
            "{}",
        )
        .await
        .unwrap();
        end_outcome_turn(&pool, "conv-a", "bad-error", "abort").await;
        let summary = read_turn_outcome(&pool, "conv-a", "bad-error").await;
        assert_eq!(summary.finish_reason, "abort");
        assert!(summary
            .error
            .unwrap()
            .contains("message_error 记录格式无效"));
    }

    #[tokio::test]
    async fn turn_outcome_result_query_failure_is_distinct_from_empty_or_absent_content() {
        let pool = outcome_pool().await;
        sqlx::query("INSERT INTO messages (id, conversation_id, role, content) VALUES ('empty-result', 'conv-a', 'assistant', '')")
            .execute(&pool).await.unwrap();
        for (turn, reason, message_id) in [
            ("empty", "stop", Some("empty-result")),
            ("missing-row", "end_turn", Some("absent-result")),
            ("no-message", "stop", None),
            ("real-error", "abort", Some("empty-result")),
        ] {
            let ctx = EventCtx::new("conv-a", turn, "a1");
            if turn == "real-error" {
                event_log::log_message_error(&pool, &ctx, "empty-result", "auth", "真实终止原因")
                    .await;
            } else {
                // 正常终态仍需忽略已经恢复的历史错误。
                event_log::log_message_error(
                    &pool,
                    &ctx,
                    "empty-result",
                    "network",
                    "历史已恢复错误",
                )
                .await;
            }
            event_log::log_turn_ended(
                &pool,
                &ctx,
                message_id,
                &event_log::TurnEndedPayload {
                    v: 1,
                    termination: reason.into(),
                    rounds: 1,
                    usage: None,
                    user_token_count: None,
                },
            )
            .await;
        }
        for turn in ["empty", "missing-row", "no-message"] {
            let summary = read_turn_outcome(&pool, "conv-a", turn).await;
            assert!(summary.final_text.is_empty());
            assert!(summary.error.is_none(), "合法空结果不应变成错误：{turn}");
        }
        // 故障注入只破坏正文查询；事件表及本回合终态仍可读。
        sqlx::query("ALTER TABLE messages RENAME COLUMN content TO unavailable_content")
            .execute(&pool)
            .await
            .unwrap();
        let unreadable = read_turn_outcome(&pool, "conv-a", "empty").await;
        assert_eq!(unreadable.finish_reason, "stop");
        assert!(unreadable.error.unwrap().contains("读取回合结果失败"));
        let failed = read_turn_outcome(&pool, "conv-a", "real-error").await;
        assert_eq!(failed.error.as_deref(), Some("真实终止原因"));
        let no_message = read_turn_outcome(&pool, "conv-a", "no-message").await;
        assert!(no_message.error.is_none(), "无结果消息的正常回合不查询正文");
    }

    #[test]
    fn inject_into_system_appends_block_to_existing_system() {
        let mut messages = vec![
            crate::infra::protocol::ChatMessage::from_text("system", "You are X."),
            crate::infra::protocol::ChatMessage::from_text("user", "hi"),
        ];
        inject_into_system(&mut messages, "ALWAYS use JSON.");
        // 仍是同一条 system 消息（追加块，非新增消息）
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[0].content.len(), 2);
        let joined = messages[0].content_text();
        assert!(joined.contains("You are X."));
        assert!(joined.contains("ALWAYS use JSON."));
    }

    #[test]
    fn inject_into_system_creates_system_when_absent() {
        let mut messages = vec![crate::infra::protocol::ChatMessage::from_text("user", "hi")];
        inject_into_system(&mut messages, "system rule");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[0].content_text(), "system rule");
        // 原 user 消息被推到第二位
        assert_eq!(messages[1].role, "user");
    }

    /// enabled_tools 过滤测试替身：名字即身份
    struct NamedStub(String);
    #[async_trait::async_trait]
    impl McpClient for NamedStub {
        fn name(&self) -> &str {
            &self.0
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: &str) -> crate::error::AppResult<String> {
            Ok("stub".into())
        }
    }

    /// tool_scopes 过滤测试替身：名字 + 外部 server 归属（模拟 t{idx}_ 前缀工具）
    struct ServerOwnedStub {
        name: String,
        server_id: String,
    }
    #[async_trait::async_trait]
    impl McpClient for ServerOwnedStub {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "server stub"
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        async fn execute(&self, _args: &str) -> crate::error::AppResult<String> {
            Ok("stub".into())
        }
        fn server_config_id(&self) -> Option<&str> {
            Some(&self.server_id)
        }
    }

    fn snap_of(names: &[&str]) -> std::collections::HashMap<String, Arc<dyn McpClient>> {
        names
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    Arc::new(NamedStub(n.to_string())) as Arc<dyn McpClient>,
                )
            })
            .collect()
    }

    #[test]
    fn enabled_tools_filter_narrows_and_keeps_platform() {
        let snap = snap_of(&[
            "t0_read_file",
            "t1_search_kb",
            "propose_config_change",
            "read_agent_config",
            "delegate_to_agent",
        ]);
        // 非空名单：领域工具按名单收窄，平台元工具恒保留
        let allow = vec!["t0_read_file".to_string()];
        let out = filter_tools_by_allowlist(snap.clone(), Some(&allow));
        let mut names: Vec<String> = out.keys().cloned().collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "delegate_to_agent".to_string(),
                "propose_config_change".to_string(),
                "read_agent_config".to_string(),
                "t0_read_file".to_string(),
            ]
        );
        // 空 / None：原样全量（空 ≡ 全开约定）
        assert_eq!(
            filter_tools_by_allowlist(snap.clone(), Some(&[])).len(),
            snap.len()
        );
        assert_eq!(
            filter_tools_by_allowlist(snap.clone(), None).len(),
            snap.len()
        );
    }

    /// tool_scopes 三态过滤 + 平台元工具恒保留 + 空 scopes 全开 + 与
    /// enabled_tools 串联语义（交集）。
    #[test]
    fn tool_scopes_filter_group_server_tool_forms() {
        let mut snap = snap_of(&[
            "read_file",
            "write_file",
            "search_kb",
            "propose_config_change",
        ]);
        snap.insert(
            "t6_call_tool".to_string(),
            Arc::new(ServerOwnedStub {
                name: "t6_call_tool".to_string(),
                server_id: "srv-ue5".to_string(),
            }) as Arc<dyn McpClient>,
        );

        // 组 + server + 裸名三态命中，平台元工具恒保留
        let scopes = vec![
            "group:kb".to_string(),
            "server:srv-ue5".to_string(),
            "write_file".to_string(),
        ];
        let out = filter_tools_by_scopes(snap.clone(), &scopes);
        let mut names: Vec<String> = out.keys().cloned().collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "propose_config_change".to_string(),
                "search_kb".to_string(),
                "t6_call_tool".to_string(),
                "write_file".to_string(),
            ]
        );

        // 空 scopes = 全开
        assert_eq!(filter_tools_by_scopes(snap.clone(), &[]).len(), snap.len());

        // 串联语义：scopes 收窄后再走 enabled_tools 名单 = 交集（两侧都命中才留）
        let narrowed = filter_tools_by_scopes(snap, &scopes);
        let both = filter_tools_by_allowlist(
            narrowed,
            Some(&[
                "search_kb".to_string(),
                "write_file".to_string(),
                "read_file".to_string(), // scopes 已裁，名单捞不回
            ]),
        );
        let mut names: Vec<String> = both.keys().cloned().collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "propose_config_change".to_string(),
                "search_kb".to_string(),
                "write_file".to_string(),
            ]
        );
    }
}
